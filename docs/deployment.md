# Deployment, Upgrade, and Recovery

This guide covers the supported Docker Compose deployment. Fornacast uses
PostgreSQL 17 as its only supported domain database for development, testing,
Compose, CI, and releases. See the [README](../README.md#configuration) for the
complete environment-variable reference and non-deployment configuration.

## Storage boundary

Fornacast has distinct storage roles:

- `postgres-data` contains the authoritative PostgreSQL domain database,
  including accounts, repositories, authorization, imports, releases, and
  audit state, Styx job delivery state and synchronization progress.
- `fornacast-data` is mounted at `/data` and contains bare Git repositories,
  SSH state, staging data, LocalCAS release-asset and Git LFS bytes and metadata, and
  Concord's embedded Turso/VSR configuration store.
- A remote Concord/Turso configuration store, when configured, remains outside
  both Compose volumes.

Concord's embedded database and LocalCAS metadata are infrastructure state;
they are not the Ecto domain database. A recoverable instance needs a matching
PostgreSQL dump and `fornacast-data` archive from the same maintenance window.

## First deployment

Create the deployment environment from the repository root:

```sh
cp .env.example .env
mix phx.gen.secret
```

Put the generated value in `SECRET_KEY_BASE`, set a strong
`POSTGRES_PASSWORD`, and review the other values in `.env`. Compose uses
PostgreSQL component mode: it passes `POSTGRES_DB`, `POSTGRES_USER`, and
`POSTGRES_PASSWORD` from `.env`, with host `db` and port `5432`. Do not add
`DATABASE_URL` to the Compose app environment. Set `FORNACAST_BASE_URL` to the
full public URL, including its scheme and any nonstandard port, and set
`FORNACAST_SSH_HOST` to the public SSH hostname only.

Choose a PostgreSQL-first release and replace the intentionally invalid digest
placeholder with the exact digest published for that release. If the GHCR
package is private, follow the [README authentication
steps](../README.md#deploy-a-prebuilt-release-image) with a read-only token.

Before starting any service, block public port `4000` in the firewall or
security group so the setup page is not exposed to untrusted traffic. Then
pull and start the complete deployment:

```sh
export FORNACAST_IMAGE='ghcr.io/gsmlg-dev/fornacast@sha256:REPLACE_WITH_POSTGRESQL_FIRST_RELEASE_DIGEST'
docker compose pull app db nginx
docker compose up -d --no-build
```

The database health check gates application startup. The application then runs
the legacy-data preflight and automatic PostgreSQL migrations before starting
its supervised services. Readiness succeeds only after both internal health
endpoints are ready; nginx waits for that readiness check.

The packaged release also exposes the migration command explicitly. Use it when
an operator needs to apply migrations before starting the application:

```sh
docker compose run --rm app migrate
```

For a standalone release tarball, run the same command after exporting the
PostgreSQL connection environment:

```sh
/opt/fornacast/bin/fornacast migrate
```

The command applies all pending migrations and exits without starting the
supervision tree. It does not accept additional arguments.

Complete `/setup` from the local host or through an SSH tunnel before opening
public port `4000`. Publish only nginx on `4000` and SSH on `2222` by default.
Ports `4890` and `4891` are internal. To choose another SSH port, set
`FORNACAST_SSH_PORT` in `.env` to an available unprivileged port such as
`22222`. The app listens on that port and uses it in clone URLs. Compose maps
the same port on the host. After changing it, recreate the app, restart nginx
and check `git ls-remote` against the updated SSH clone URL.

## GitHub Device Flow connections

Set `FORNACAST_GITHUB_CREDENTIAL_KEYS` and
`FORNACAST_GITHUB_CREDENTIAL_ACTIVE_KEY_ID` before connecting accounts; the same
keyring encrypts saved access and refresh tokens. Preserve existing keys during
upgrades and backups. Missing keys disable credential operations while the
forge remains available.

`FORNACAST_GITHUB_DEVICE_CLIENT_ID` defaults to `Iv23lizCVE3E24s7fCA0` in
development, releases and Compose. Override it to use your own GitHub App and
enable Device Flow in its settings. No client secret is needed. Install the
App with access and permissions for the repositories you intend to import or
synchronize. Users connect through **Settings → GitHub**. Device Flow is
independent of the optional numeric App ID/private-key/webhook configuration.

Saved App tokens renew before use. A rejected or expired refresh token, an
abandoned refresh, or a dispatched request with an uncertain outcome requires
the user to reconnect. Do not retry an old one-use refresh token manually.
PostgreSQL holds encrypted token metadata; retain the existing paired
PostgreSQL dump and `fornacast-data` filesystem backup boundary.

## Upgrades

Use stop-before-start upgrades. Only one Fornacast node may mount
`fornacast-data`, and rolling or concurrent writers are unsupported.

Before replacing an image:

1. Read the release notes and confirm the image was built for PostgreSQL.
2. Create the paired backup described below and save deployment secrets
   separately.
3. Pin the new image by its exact digest in `FORNACAST_IMAGE`.
4. Pull and recreate the Compose services. Boot-time migrations complete before
   the new application becomes ready.
5. Check the public health path and normal Git access.

PostgreSQL 17 is the supported server major. Do not point a newer PostgreSQL
major at the existing `postgres-data` volume. A server-major change requires a
separately planned, tested PostgreSQL upgrade or logical dump/restore procedure
and a rollback-ready paired filesystem backup.

### GitHub task executor migration

GitHub synchronization uses Styx (`:styx`) and its `styx_jobs` table in the
existing PostgreSQL domain database. Apply the normal stop-before-start upgrade
policy when replacing the previous import/PAT polling workers: old and new
executors must not run concurrently. Boot migrations precede the new supervisor.

Existing task records, staged repositories, checkpoints and publication evidence
are retained. Recovery schedules claimable work from those records and respects
unexpired operation leases. Do not clear leases or reset running tasks to force
an immediate retry; a crashed writer's work becomes eligible after its lease
expires. Keep the paired PostgreSQL and `fornacast-data` backup boundary.

Queue completion represents an execution step, not completion of an entire
organization sync. Check the organization's task page for repository results,
warnings, retry timing and the final business outcome. Job pruning does not
remove the domain task history. Destructive staging cleanup retains its separate
recovery and cancellation safeguards.

Control, discovery, import, update and maintenance have separate queues.
Execution steps time out after one hour; orphan rescue waits two hours, so a
legitimate execution is stopped before its delivery can be rescued. Real errors
exhaust after five attempts. Explicitly paused tasks retain their work and receive
a fresh inactivity window when resumed; pausing does not count as progress.

### Existing Turso Ecto installations

There is no automatic Turso-to-PostgreSQL domain-data migration. If the legacy
Ecto file exists at `FORNACAST_LEGACY_TURSO_DATABASE_PATH` (default
`/data/fornacast.db`), the PostgreSQL release stops before migrations.

Back up the legacy database and matching filesystem state, then deliberately
migrate the data through an operator-managed process or abandon it. Set
`FORNACAST_ACKNOWLEDGE_LEGACY_TURSO_DATA=true` only after making that decision;
the acknowledgement does not import data. Archive or remove the legacy file
afterward so the override is no longer required. The retained Turso Ecto path
is dormant compile-only compatibility, not a supported runtime database.

Migration `20260825000430` generates balanced conjunctions for the dormant
Turso cleanup evidence constraint. This preserves its predicates and their
order while keeping the expression within Turso's parser depth limit; it also
requires the ExTurso native execution-stack fix tracked in
[concord#90](https://github.com/gsmlg-dev/concord/issues/90).
PostgreSQL constraint SQL is unchanged.

Editing that migration affects only databases where it has not run. It does
not update a constraint already installed in a legacy Turso database. Do not
edit `sqlite_schema`, delete the recorded migration version, or rerun it over
existing tables. An operator retaining legacy data must stop all writers and
back up the database and matching filesystem before planning an offline
export/rebuild into a fresh schema. Review the complete schema (including
foreign keys, indexes, triggers, and constraints), validate copied rows against
the new constraints, compare row counts, and check database integrity and
foreign-key violations before considering a cutover. Test the procedure on a
copy and retain the original backup. No automatic Turso schema upgrade is
provided; PostgreSQL 17 remains the supported domain database.

## Backup

Choose a new backup directory path. The backup causes downtime while `app` and
`nginx` are stopped, but leaves `db` running for `pg_dump`:

```sh
scripts/compose_backup.sh BACKUP_DIR
```

The script takes a recovery lock and creates exactly:

- `fornacast.dump`, a custom-format PostgreSQL dump;
- `fornacast-data.tgz`, the matching `/data` volume archive; and
- `SHA256SUMS`, covering both artifacts.

It restarts `app` and `nginx` only after both artifacts are durable. If backup
fails after stopping writers, they remain stopped; inspect the partial backup
and any reported recovery-lock cleanup failure before restarting services.

The backup does not include `.env` or external secrets. Store
`SECRET_KEY_BASE`, PostgreSQL credentials, GitHub credential keyring values,
and Concord/Turso credentials separately in a secrets system. If Concord uses
a remote Turso store, take a provider-native backup or snapshot during the same
maintenance window; the local archive cannot contain that remote state.

## Restore

Restore replaces the target PostgreSQL database and all contents of
`fornacast-data`. Use the complete, matching artifact set and explicit
confirmation:

```sh
scripts/compose_restore.sh BACKUP_DIR --confirm-destroy
```

Before mutation, the script stages regular non-symlink artifacts, verifies the
two-entry checksum manifest, checks the PostgreSQL dump with `pg_restore`, and
lists the filesystem archive. It then stops `app` and `nginx`, recreates the
configured database, restores both data stores, starts the writers, and runs
the public API proxy smoke check. Older restored schemas advance through the
normal boot-time migrations.

If restore fails after writers stop, they remain stopped. Repair or replace the
recovery set and inspect any reported recovery lock before manually restarting
services. Never combine a dump and archive from different maintenance windows.

## Check shared storage

Use the running release's RPC interface to inspect release and LFS inventory
and free space. Only the operator running the command sees the digest report.

```sh
docker compose exec -T app /app/bin/fornacast rpc \
  'IO.inspect(ForgeReleases.StorageMaintenance.inventory())'
docker compose exec -T app /app/bin/fornacast rpc \
  'IO.inspect(ForgeReleases.StorageMaintenance.verify_page(nil, 25), limit: :infinity)'
```

Inventory reports logical bytes per ledger. A digest shared by a release and
LFS appears in both totals. A release tombstone can retain the original size
even after reclamation. Check the reported filesystem capacity for available
space and inodes.

Verification reads each distinct ready digest once per pass and checks size
and content under the same lock as publication and reclamation. It leaves
bytes and database state unchanged. Pass the last `next_cursor` string as the
first argument until it is `nil`. Pages accept 1–100 keys. Use smaller pages
for large files. A key withdrawn before its lock was acquired is counted as
skipped. New keys behind a live cursor are checked on the next pass. Use a
restored copy without writers for a consistent audit.

If a page reports missing or mismatched objects, preserve both stores and
check the same digests in a known good paired backup. For transient storage
errors, restore availability and rerun that page. Never unlink a shared CAS
file directly. Automatic release maintenance checks active assets, unfinished
uploads and LFS inventory before scheduling reclamation and checks them again
under the digest lock. This audit covers the ready SQL inventory. It does
not discover untracked files on disk.

## Rehearse recovery with disposable data

For a local drill, use a test PostgreSQL 17 server with permission to create
databases, matching PostgreSQL client tools, Git, OpenSSL, tar and sha256sum.
Set `PGHOST` to the local socket directory or loopback. Set the other PG
connection variables for that test server.

```sh
MIX_ENV=test mix compile
scripts/local_recovery_drill.sh
```

The drill creates two randomly named databases and private data directories.
It writes a Git branch, tag, LFS object, release asset and Concord marker.
After the writer VM exits, it takes a paired dump and archive, checks their
hashes and restores into the second database and directory. A fresh VM checks
the original ref, `git fsck`, the marker and both payloads. Cleanup drops only
databases created during that run.

The Compose E2E job also exercises the actual backup and destructive restore
scripts in its disposable project. It verifies that post-backup changes are
gone, clones over SSH and downloads the LFS object with Git LFS. Rehearse
your own backups in a separate deployment with matching secrets before
relying on them.

## Repository cache benchmark

Run `elixir -r apps/git_core/lib/git_core/cache.ex scripts/bench_repository_cache.exs`
on the same host before and after cache changes. It reports median and p95
microseconds across 200 cache hits at 16, 128 and 512 populated tree pages.
Each synthetic page holds 32 entries. Use separate client measurements for
end-to-end Git transfer and checkout times.

## External PostgreSQL

A non-Compose release must use exactly one PostgreSQL connection mode:

- URL mode sets a nonempty `DATABASE_URL` and leaves all PostgreSQL component
  variables unset.
- Component mode leaves `DATABASE_URL` unset and sets nonempty
  `POSTGRES_HOST`, `POSTGRES_DB`, `POSTGRES_USER`, and `POSTGRES_PASSWORD`;
  `POSTGRES_PORT` defaults to `5432`.

Mixed, partial, or blank modes fail before the Repo starts. Hosted providers
normally use URL mode and their normal URI encoding rules. Component-mode
passwords are passed as exact values. These non-Compose deployments need their
own PostgreSQL backup, filesystem snapshot, readiness, and public-proxy
procedures with the same paired-state and single-writer guarantees.
