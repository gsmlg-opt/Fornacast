#!/usr/bin/env bash
# Run only inside the disposable default-distribution E2E project.
set -euo pipefail
umask 077
if [[ "${GITHUB_ACTIONS:-}" != true || ! "${GITHUB_RUN_ID:-}" =~ ^[0-9]+$ ||
      ! "${GITHUB_RUN_ATTEMPT:-}" =~ ^[0-9]+$ ||
      "${COMPOSE_PROJECT_NAME:-}" != "fornacast-e2e-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}" ||
      "${POSTGRES_DB:-}" != fornacast_compose_e2e ]]; then
  echo "recovery drill requires the isolated E2E project" >&2
  exit 64
fi
cd "$(dirname "$0")/.."
unset COMPOSE_FILE
test -f compose-e2e/id_ed25519
test -s compose-e2e/known_hosts
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
export NO_PROXY="${NO_PROXY:-},127.0.0.1,localhost" no_proxy="${no_proxy:-},127.0.0.1,localhost"
export GIT_TERMINAL_PROMPT=0 GIT_CONFIG_GLOBAL="$stage/gitconfig" GIT_CONFIG_NOSYSTEM=1
export GIT_SSH_COMMAND="ssh -F /dev/null -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=$PWD/compose-e2e/known_hosts -i $PWD/compose-e2e/id_ed25519"
rpc() { docker compose exec -T app /app/bin/fornacast rpc "$1"; }
FORNACAST_SSH_PORT=22222 docker compose config --format json | python3 -c '
import json, sys
app = json.load(sys.stdin)["services"]["app"]
assert str(app["environment"]["FORNACAST_SSH_PORT"]) == "22222"
assert any(int(p["target"]) == 22222 and int(p["published"]) == 22222 for p in app["ports"])
'
docker compose cp scripts/storage_drill.exs app:/tmp/storage_drill.exs
rpc 'Code.require_file("/tmp/storage_drill.exs"); :ok = Fornacast.StorageDrill.seed()' | tee "$stage/write.log"
scripts/compose_backup.sh "$stage/recovery-set"

# Both sentinels must disappear. Merely restarting the original containers must fail this check.
rpc '
  actor = ForgeAccounts.get_user_by_username("compose")
  {:ok, _} = ForgeRepos.create_repository(actor, %{name: "post-backup", slug: "post-backup"})
  :ok = Fornacast.ConfigStore.put("storage-drill", "after-backup")
  File.write!("/data/post-backup-marker", "restore must remove this")
'
scripts/compose_restore.sh "$stage/recovery-set" --confirm-destroy
rpc '
  nil = ForgeRepos.get_repository("compose", "post-backup")
  false = File.exists?("/data/post-backup-marker")
  Code.require_file("/tmp/storage_drill.exs")
  :ok = Fornacast.StorageDrill.verify()
' | tee "$stage/verify.log"
ref=$(sed -n 's/^recovery check passed refs=\([0-9a-f]*\) .*/\1/p' "$stage/write.log")
[[ "$ref" =~ ^[a-f0-9]{40}$ ]]
grep -F "recovery check passed refs=$ref " "$stage/verify.log"

git lfs install --skip-repo
GIT_LFS_SKIP_SMUDGE=1 git clone --branch main ssh://compose@127.0.0.1:2222/compose/recovery-drill.git "$stage/checkout"
test "$(git -C "$stage/checkout" rev-parse HEAD)" = "$ref"
git -C "$stage/checkout" fsck --full
git -C "$stage/checkout" lfs pull
printf 'Fornacast recovery drill LFS payload\n' | cmp - "$stage/checkout/payload.bin"
echo 'Compose recovery, SSH clone and LFS checkout passed'
