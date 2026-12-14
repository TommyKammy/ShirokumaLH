#!/bin/sh
set -eu
base=http://lakekeeper:8181/management/v1
if curl -fs "$base/warehouse" | grep -Eq '"name" *: *"shirokuma"'; then exit 0; fi
status=$(curl -sS -o /dev/null -w '%{http_code}' "$base/bootstrap" -H 'Content-Type: application/json' -d '{"accept-terms-of-use":true}')
case "$status" in 2??|409) ;; *) echo "bootstrap HTTP $status" >&2; exit 1;; esac
if curl -fsS "$base/warehouse" | grep -Eq '"name" *: *"shirokuma"'; then exit 0; fi
# Credentials are generated hex strings. Do not pass the request body on argv.
curl -fsS "$base/warehouse" -H 'Content-Type: application/json' -o /dev/null --data-binary @- <<JSON
{"warehouse-name":"shirokuma","storage-profile":{"type":"s3","bucket":"warehouse","region":"us-east-1","endpoint":"http://seaweedfs:8333","path-style-access":true,"flavor":"s3-compat","sts-enabled":false},"storage-credential":{"type":"s3","credential-type":"access-key","aws-access-key-id":"$LH_ACCESS","aws-secret-access-key":"$LH_SECRET"}}
JSON
