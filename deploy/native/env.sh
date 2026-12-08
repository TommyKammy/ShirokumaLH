# deploy/native/compose.yaml に向けるエンジンの設定（開発用の固定値）。`source deploy/native/env.sh`
export SHIROKUMA_CATALOG_TYPE=lakekeeper
export SHIROKUMA_CATALOG_VERSION=0.15.1
export SHIROKUMA_CATALOG_URI=http://localhost:8181/catalog
export SHIROKUMA_WAREHOUSE=shirokuma
export SHIROKUMA_S3_ENDPOINT=http://localhost:8333
export SHIROKUMA_S3_REGION=us-east-1
export SHIROKUMA_S3_ACCESS_KEY_ID=shirokuma-dev
export SHIROKUMA_S3_SECRET_ACCESS_KEY=shirokuma-dev-secret
export SHIROKUMA_S3_PATH_STYLE=true
