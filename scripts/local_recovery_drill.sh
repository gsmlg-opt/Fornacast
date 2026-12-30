#!/usr/bin/env bash
# Uses only two databases created in this run. Never replaces an existing DB.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."

case "${PGHOST:-}" in
  *,*) echo "set PGHOST to one local server" >&2; exit 64 ;;
  /*|127.0.0.1|localhost) ;;
  *) echo "set PGHOST to a local PostgreSQL 17 socket directory or loopback" >&2; exit 64 ;;
esac
for tool in mix pg_dump pg_restore createdb dropdb tar git openssl sha256sum; do
  command -v "$tool" >/dev/null || { echo "missing $tool" >&2; exit 69; }
done
unset PGDATABASE PGSERVICE PGHOSTADDR
export MIX_ENV=test FORNACAST_DATABASE_ADAPTER=postgres
stage=$(mktemp -d "${TMPDIR:-/tmp}/fornacast-drill.XXXXXXXX")
stage=$(cd "$stage" && pwd -P)
src="fornacast_drill_$(openssl rand -hex 8)"
dst="${src}_restored"
created=()
cleanup() {
  local status=$? db
  for db in "${created[@]}"; do
    if ! dropdb --maintenance-db=postgres "$db"; then
      echo "could not remove drill database $db" >&2
      status=1
    fi
  done
  rm -rf -- "$stage"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

for db in "$src" "$dst"; do
  createdb --maintenance-db=postgres "$db"
  created+=("$db")
done

export POSTGRES_TEST_DB=$src
export FORNACAST_DRILL_DATA="$stage/source"
mkdir "$FORNACAST_DRILL_DATA" "$stage/restored"
mix ecto.migrate --quiet --no-compile
run_phase() {
  mix run --no-compile --no-start -r scripts/storage_drill.exs -e 'Fornacast.StorageDrill.local(hd(System.argv()))' -- "$1"
}
run_phase write | tee "$stage/write.log"

# The writer VM has exited. Snapshot both stores in the same quiet window.
pg_dump --format=custom --no-owner --no-privileges "$src" > "$stage/fornacast.dump"
tar -C "$stage/source" -czf "$stage/fornacast-data.tgz" .
(
  cd "$stage"
  sha256sum fornacast.dump fornacast-data.tgz > SHA256SUMS
  sha256sum -c SHA256SUMS
)
pg_restore --exit-on-error --no-owner --no-privileges --dbname="$dst" "$stage/fornacast.dump"
tar -C "$stage/restored" -xzf "$stage/fornacast-data.tgz"
export POSTGRES_TEST_DB=$dst FORNACAST_DRILL_DATA="$stage/restored"
run_phase verify | tee "$stage/verify.log"
receipt=$(grep '^recovery check passed refs=' "$stage/write.log")
grep -Fx -- "$receipt" "$stage/verify.log" >/dev/null
echo 'Paired PostgreSQL and filesystem recovery passed'
