#!/bin/sh
# SeaweedFS は HTTP 応答が可能でも、filer と S3 の一覧・作成が
# 使えるまで時間がかかる。一覧の失敗を「バケットなし」とみなさず、
# 上限付きで確認・作成・再確認する（最大でも約136秒）。
set -eu

MASTER=seaweedfs:9333
BUCKET=warehouse
COMMAND_TIMEOUT=10
MAX_ATTEMPTS=8
MAX_CREATES=3
RETRY_INTERVAL=2

list_buckets() {
  printf 's3.bucket.list\n' | timeout "$COMMAND_TIMEOUT" weed shell -master="$MASTER"
}

create_bucket() {
  printf 's3.bucket.create -name %s\n' "$BUCKET" |
    timeout "$COMMAND_TIMEOUT" weed shell -master="$MASTER"
}

has_bucket() {
  printf '%s\n' "$1" | grep -Eq '^[[:space:]]*'"$BUCKET"'([[:space:]]|$)'
}

attempt=1
list_failures=0
creates=0
create_failures=0
last_list=not-attempted
last_create=not-attempted
final_create=0
final_verify=not-needed

while [ "$attempt" -le "$MAX_ATTEMPTS" ]; do
  if list_output=$(list_buckets); then
    if has_bucket "$list_output"; then
      echo "create-bucket: bucket $BUCKET is ready (attempt $attempt/$MAX_ATTEMPTS)"
      exit 0
    fi
    last_list=missing
    if [ "$last_create" = ok ]; then
      echo "create-bucket: bucket $BUCKET is not listed yet; re-checking" >&2
    elif [ "$creates" -lt "$MAX_CREATES" ]; then
      if [ "$attempt" -eq "$MAX_ATTEMPTS" ]; then
        final_create=1
      fi
      creates=$((creates + 1))
      if create_bucket; then
        last_create=ok
        echo "create-bucket: requested $BUCKET creation ($creates/$MAX_CREATES); verifying"
      else
        rc=$?
        last_create="exit $rc"
        create_failures=$((create_failures + 1))
        echo "create-bucket: creation of $BUCKET failed or raced (exit $rc, attempt $creates/$MAX_CREATES); re-checking" >&2
      fi
    fi
  else
    rc=$?
    last_list="exit $rc"
    list_failures=$((list_failures + 1))
    echo "create-bucket: bucket list failed (exit $rc, attempt $attempt/$MAX_ATTEMPTS)" >&2
  fi
  attempt=$((attempt + 1))
  if [ "$attempt" -le "$MAX_ATTEMPTS" ]; then
    sleep "$RETRY_INTERVAL"
  fi
done

if [ "$final_create" -eq 1 ]; then
  final_verify=done
  sleep "$RETRY_INTERVAL"
  if list_output=$(list_buckets); then
    if has_bucket "$list_output"; then
      echo "create-bucket: bucket $BUCKET is ready (final verification)"
      exit 0
    fi
    last_list=missing
    echo "create-bucket: bucket $BUCKET is not listed after final create" >&2
  else
    rc=$?
    last_list="exit $rc"
    list_failures=$((list_failures + 1))
    echo "create-bucket: bucket list failed during final verification (exit $rc)" >&2
  fi
fi

echo "create-bucket: failed to confirm bucket $BUCKET after $MAX_ATTEMPTS attempts (list_failures=$list_failures, last_list=$last_list, creates=$creates, create_failures=$create_failures, last_create=$last_create, final_verify=$final_verify)" >&2
exit 1
