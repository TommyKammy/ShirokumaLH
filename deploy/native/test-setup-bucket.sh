#!/bin/sh
# Mock regression tests for setup-bucket.sh. No Docker or network is used.
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
script=$here/setup-bucket.sh
tmp=$(mktemp -d "${TMPDIR:-/tmp}/setup-bucket-test.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/bin"

cat >"$tmp/bin/timeout" <<'EOF'
#!/bin/sh
[ $# -ge 2 ] || exit 99
printf '%s\n' "$1" >>"$MOCK_STATE/timeout.log"
shift
exec "$@"
EOF

cat >"$tmp/bin/sleep" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$MOCK_STATE/sleep.log"
EOF

cat >"$tmp/bin/weed" <<'EOF'
#!/bin/sh
if [ "${1:-}" != shell ] || [ "${2:-}" != -master=seaweedfs:9333 ]; then
  echo "unexpected weed arguments: $*" >&2
  exit 90
fi
command=$(cat)
printf '%s\n' "$command" >>"$MOCK_STATE/commands.log"

read_plan() {
  plan=$MOCK_STATE/$1.plan
  counter=$MOCK_STATE/$1.count
  n=0
  [ -f "$counter" ] && n=$(cat "$counter")
  n=$((n + 1))
  printf '%s\n' "$n" >"$counter"
  total=$(wc -l <"$plan" | tr -d ' ')
  if [ "$n" -le "$total" ]; then
    sed -n "${n}p" "$plan"
  else
    tail -n 1 "$plan"
  fi
}

case "$command" in
  s3.bucket.list) line=$(read_plan list) ;;
  "s3.bucket.create -name warehouse") line=$(read_plan create) ;;
  *)
    echo "unexpected weed command: $command" >&2
    exit 91
    ;;
esac

rc=${line%%|*}
out=${line#*|}
if [ -n "$out" ]; then printf '%s\n' "$out"; fi
exit "$rc"
EOF
chmod +x "$tmp/bin/timeout" "$tmp/bin/sleep" "$tmp/bin/weed"

case_dir=
status=0

new_case() {
  case_dir=$tmp/$1
  mkdir -p "$case_dir"
}

invoke() {
  if PATH="$tmp/bin:$PATH" MOCK_STATE="$case_dir" sh "$script" \
    >"$case_dir/stdout" 2>"$case_dir/stderr"; then
    status=0
  else
    status=$?
  fi
}

count() {
  if [ -f "$case_dir/$1.count" ]; then cat "$case_dir/$1.count"; else echo 0; fi
}

lines() {
  if [ -f "$case_dir/$1" ]; then wc -l <"$case_dir/$1" | tr -d ' '; else echo 0; fi
}

assert_eq() {
  if [ "$1" != "$2" ]; then
    echo "FAIL: $case_dir: $3: expected '$2', got '$1'" >&2
    exit 1
  fi
}

assert_contains() {
  if ! grep -Fq -- "$2" "$case_dir/$1"; then
    echo "FAIL: $case_dir: $3: '$2' not found in $1" >&2
    sed -n '1,20p' "$case_dir/$1" >&2 || true
    exit 1
  fi
}

check_bounds() {
  total=$(( $(count list) + $(count create) ))
  assert_eq "$(lines timeout.log)" "$total" "each weed command uses timeout"
  while IFS= read -r bound; do
    case "$bound" in
      ''|*[!0-9]*) echo "FAIL: $case_dir: invalid timeout '$bound'" >&2; exit 1 ;;
    esac
    if [ "$bound" -lt 1 ] || [ "$bound" -gt 30 ]; then
      echo "FAIL: $case_dir: timeout out of range: $bound" >&2
      exit 1
    fi
  done <"$case_dir/timeout.log"
}

# Already restored: exact bucket is present and create is never called.
new_case restored
printf '0|  warehouse\tsize:123\n' >"$case_dir/list.plan"
printf '1|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 1 "list calls"
assert_eq "$(count create)" 0 "create calls"
assert_eq "$(lines sleep.log)" 0 "sleep calls"
assert_contains stdout "bucket warehouse is ready" "ready message"
check_bounds

# Transient bucket-list failure must not be treated as an empty bucket.
new_case transient-list-failure
printf '124|\n0|  warehouse\tsize:5\n' >"$case_dir/list.plan"
printf '1|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 2 "list calls"
assert_eq "$(count create)" 0 "create calls"
assert_eq "$(cat "$case_dir/sleep.log")" 2 "retry interval"
assert_contains stderr "bucket list failed" "list failure diagnostic"
check_bounds

# Initial empty state: create once, then re-list until the bucket is visible.
new_case initial
printf '0|\n0|\n0|  warehouse\tsize:0\n' >"$case_dir/list.plan"
printf '0|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 3 "list calls"
assert_eq "$(count create)" 1 "create calls"
assert_eq "$(lines sleep.log)" 2 "sleep calls"
assert_contains stdout "requested warehouse creation" "create message"
assert_contains stderr "not listed yet" "verification diagnostic"
check_bounds

# Similar names are not an exact warehouse match.
new_case exact-match
printf '0|  warehouse2\tsize:1\n0|  warehouse-old\tsize:1\n0|  warehouse\tsize:1\n' >"$case_dir/list.plan"
printf '0|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 3 "list calls"
assert_eq "$(count create)" 1 "create calls"
check_bounds

# Creation race: a failed create is followed by a successful re-check.
new_case creation-race
printf '0|\n0|  warehouse\tsize:9\n' >"$case_dir/list.plan"
printf '1|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 2 "list calls"
assert_eq "$(count create)" 1 "create calls"
assert_contains stderr "failed or raced" "race diagnostic"
check_bounds

# Empty list first appears on the last attempt: after creating, verify once more.
new_case final-attempt-create-success
printf '124|\n124|\n124|\n124|\n124|\n124|\n124|\n0|\n0|  warehouse\tsize:11\n' >"$case_dir/list.plan"
printf '0|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 9 "list calls"
assert_eq "$(count create)" 1 "create calls"
assert_eq "$(lines sleep.log)" 8 "sleep calls"
assert_contains stdout "final verification" "final verification message"
check_bounds

# A creation race on the last attempt also gets the final verification.
new_case final-attempt-create-race
printf '124|\n124|\n124|\n124|\n124|\n124|\n124|\n0|\n0|  warehouse\tsize:11\n' >"$case_dir/list.plan"
printf '1|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 0 "exit status"
assert_eq "$(count list)" 9 "list calls"
assert_eq "$(count create)" 1 "create calls"
assert_eq "$(lines sleep.log)" 8 "sleep calls"
assert_contains stderr "failed or raced" "race diagnostic"
assert_contains stdout "final verification" "final verification message"
check_bounds

# Failure of the extra final verification does not trigger another create.
new_case final-attempt-verify-failure
printf '124|\n124|\n124|\n124|\n124|\n124|\n124|\n0|\n0|\n' >"$case_dir/list.plan"
printf '0|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 1 "exit status"
assert_eq "$(count list)" 9 "list calls"
assert_eq "$(count create)" 1 "create calls"
assert_eq "$(lines sleep.log)" 8 "sleep calls"
assert_contains stderr "not listed after final create" "final verification diagnostic"
assert_contains stderr "final_verify=done" "failure summary"
check_bounds

# Persistent list failure: fail clearly without ever attempting create.
new_case persistent-list-failure
printf '124|\n' >"$case_dir/list.plan"
printf '0|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 1 "exit status"
assert_eq "$(count list)" 8 "list calls"
assert_eq "$(count create)" 0 "create calls"
assert_eq "$(lines sleep.log)" 7 "sleep calls"
assert_contains stderr "failed to confirm bucket warehouse after 8 attempts" "failure summary"
assert_contains stderr "list_failures=8, last_list=exit 124, creates=0" "list diagnostics"
check_bounds

# Persistent create failure: bounded attempts and a clear failure summary.
new_case persistent-create-failure
printf '0|\n' >"$case_dir/list.plan"
printf '1|\n' >"$case_dir/create.plan"
invoke
assert_eq "$status" 1 "exit status"
assert_eq "$(count list)" 8 "list calls"
assert_eq "$(count create)" 3 "create calls"
assert_eq "$(lines sleep.log)" 7 "sleep calls"
assert_contains stderr "failed to confirm bucket warehouse after 8 attempts" "failure summary"
assert_contains stderr "creates=3, create_failures=3" "create diagnostics"
check_bounds

echo "OK setup-bucket regression"
