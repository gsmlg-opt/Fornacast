# AGENTS.md

Guidance for AI coding agents working in the Fornacast repository.

## 1. Project Overview & Intent

Fornacast is a self-hosted Git forge. Its current scope includes Git over SSH and HTTP, Git LFS, repository browsing, issues, pull requests, releases, GitHub import and synchronization, a documented GitHub-compatible REST subset and read-only GraphQL.

**Architecture**

- Elixir **umbrella** monorepo under `apps/`, released as a single OTP release named `fornacast`.
- Domain contexts (`forge_accounts`, `forge_repos`, `forge_issues`, `forge_pulls`, `forge_releases`) own Ecto schemas and business rules.
- Shared infra (`fornacast`) owns `Fornacast.Repo`, migrations, Concord-backed config (`Fornacast.ConfigStore`), storage paths, setup, and audit.
- `forge_imports` owns one-time bootstrap and saved-credential organization synchronization. Permanent mirror state lives in `forge_mirrors`.
- `forge_github` owns GitHub provider authentication, transport, and webhook primitives.
- `forge_mirrors` owns provider-neutral organization/repository mirror policy and durable state.
- Domain apps emit through `Fornacast.DomainOutbox`; they must never call `ForgeMirrors` directly.
- `fornacast_component` owns project Git renderers and shared repository layout as a pure presentation library. Web owns typed projection/routes; the component app depends only on Phoenix/DuskMoon foundations.
- Presentation is split: Phoenix web (`fornacast_web`) and a separate Gaoxy REST listener (`fornacast_api`).
- Git I/O: Rust NIF over gitoxide (`git_core`) + Erlang/OTP SSH daemon (`git_transport`).
- **PostgreSQL 17 is the supported/default domain database** for development,
  test, Compose, CI, E2E, and releases.
- App-level key/value config uses **Concord's separate embedded Turso/VSR
  configuration store**. It is not the Ecto domain database.

One-time imports include release binaries. Explicitly enrolled permanent PAT
mirrors synchronize branches, tags and reachable LFS objects. Wiki repositories
and release binaries remain outside permanent mirroring. See the README for the
separate scope of saved-credential organization sync and GitHub App acceptance.
Local forks support cross-repository pulls in a common public network.
CI and packages remain outside the current release scope. Write-side
policy rejects force-push and branch/tag deletion.

`git_lfs` and `forge_releases` share the `forge_blobs` LocalCAS store. PostgreSQL
owns asset metadata and recovery operations. Keep reference checks inside the
digest lock and never delete a shared digest directly when removing an asset.

## 2. Quick Start / Local Environment

**Prerequisites:** Elixir 1.20 + OTP 29, Rust ≥ 1.96, Git, OpenSSH client. Use [devenv](./devenv.nix) for the pinned toolchain and managed PostgreSQL 17 service, or provide an equivalent PostgreSQL installation.

```sh
# Start PostgreSQL 17 on devenv's Unix socket and project port 55432.
# The service provisions both fornacast_dev and fornacast_test.
devenv processes up -d --strict-ports postgres
devenv processes wait --timeout 120

# Install Elixir deps and create/migrate the PostgreSQL domain database.
devenv shell -- mix deps.get
devenv shell -- mix ecto.setup

# Frontend workspace deps (npm via Mix tasks from duskmoon_npm)
devenv shell -- mix npm.ci          # CI / lockfile-faithful install
# or: devenv shell -- mix npm.install

# Run the app (web :4890, API :4891, SSH :2222)
devenv shell -- mix fornacast.run
# Open http://localhost:4890/setup on a fresh instance

# Tests use PostgreSQL and create/migrate the test DB quietly.
devenv shell -- env PGPORT=55432 mix test

# Format check / format
devenv shell -- mix format --check-formatted
devenv shell -- mix format

# Compile (CI uses warnings-as-errors in prod-like builds)
devenv shell -- mix compile --warnings-as-errors

# Assets
devenv shell -- mix assets.build      # duskmoon_bundler + Tailwind
devenv shell -- mix assets.deploy     # minify + phx.digest
```

**Database adapter notes**

- Adapter selection is **compile time** and defaults to PostgreSQL. After an
  explicit adapter change, run `mix clean` and recompile; do not reuse build
  artifacts across adapters.
- Devenv PostgreSQL 17 listens on its Unix socket at port `55432` and provisions
  `fornacast_dev` and `fornacast_test`.
- PostgreSQL is the required unit, CI, E2E, import-acceptance, and release gate.
  Keep database-backed verification on the PostgreSQL build and Unix socket.
- The Turso/libSQL Ecto source path is dormant compile-only compatibility. The
  current full schema is not installable until `concord#90` is resolved, so it
  is not a supported runtime or required gate.
- Concord's Turso variables configure only its separate embedded configuration
  store. They never configure `Fornacast.Repo`.

**Headless first admin**

```sh
devenv shell -- mix fornacast.admin.create \
  --username alice \
  --email alice@example.com \
  --password "correct horse battery staple"
```

**Default local endpoints**

| Service | URL |
|--------|-----|
| Web | `http://localhost:4890` |
| REST API | `http://localhost:4891/api/v3` |
| SSH | `ssh://USER@localhost:2222/USER/REPO.git` |

See root `README.md` for Docker Compose, env vars, and backup guidance.

## 3. Repository Structure & Key Directories

```
Fornacast/
├── apps/
│   ├── fornacast/           # Shared infra: Repo, migrations, ConfigStore, Setup, Audit, Storage
│   ├── forge_accounts/      # Users, orgs, passwords, SSH keys, API keys/scopes
│   ├── forge_repos/         # Repositories, collaborators, Fornacast.Access authorization
│   ├── forge_blobs/         # Shared LocalCAS storage
│   ├── forge_github/        # GitHub integration and credentials
│   ├── forge_imports/       # Imports and organization sync
│   ├── forge_mirrors/       # Permanent mirror policy and durable state
│   ├── forge_issues/        # Issues and comments
│   ├── forge_pulls/         # Pull requests and merges
│   ├── forge_releases/      # Releases and release assets
│   ├── git_core/            # Git read/write API; Rustler NIF in native/fornacast_git_core/
│   ├── git_lfs/             # LFS objects, transfers and reachability
│   ├── git_transport/       # OTP SSH daemon, upload-pack / receive-pack
│   ├── fornacast_component/ # Shared presentation components
│   ├── fornacast_web/       # Phoenix HTML UI, Git-over-HTTP, assets/
│   └── fornacast_api/       # GitHub-compatible REST (/api/v3), versioned serializers
├── config/                  # config.exs, runtime.exs, env-specific configs
├── deploy/nginx/            # Compose public reverse proxy (same-origin web + API)
├── docs/superpowers/        # Design specs and implementation plans
├── scripts/                 # Smoke helpers, OpenAPI prune, release helpers
├── mix.exs                  # Umbrella + release + aliases
├── package.json             # npm workspaces: apps/*
├── Dockerfile               # Multi-stage release image
├── docker-compose.yml
├── CLAUDE.md                # DuskMoon UI hard rules (also apply here)
└── README.md                # Human operator docs
```

**Where things live**

| Concern | Location |
|--------|----------|
| Migrations | `apps/fornacast/priv/repo/migrations/` |
| Domain APIs | `ForgeAccounts`, `ForgeRepos` context modules |
| AuthZ | `Fornacast.Access` (+ `ForgeRepos.fetch_authorized_repository/4`) |
| Web templates | `apps/fornacast_web/.../controllers/*_html*.ex` and `*.heex` |
| CSS/JS | `apps/fornacast_web/assets/` (Tailwind 4 + `@duskmoon-dev/core/plugin`) |
| API plugs/serializers | `apps/fornacast_api/lib/fornacast_api/{plugs,serializers,validators,controllers}/` |
| Rust NIF | `apps/git_core/native/fornacast_git_core/` |
| Tests | `apps/*/test/` (ExUnit; API has OpenAPI/contract tests) |

## 4. Agent Guidelines & Code Conventions

### Language / Framework Rules

- Write Elixir dependency ranges as `~> X.Y`.
- Prefer **context-module public APIs** (`ForgeAccounts`, `ForgeRepos`, `GitCore`, `Fornacast.*`) over reaching into schemas or Repo from controllers.
- Keep authorization at the domain boundary (`Fornacast.Access` / `fetch_authorized_repository`). Do not invent ad-hoc permission checks in controllers.
- Domain functions typically return `{:ok, t}` / `{:error, atom | {:validation, _} | ...}` tuples. Map API errors through `FornacastAPI.Error.from_domain/2`.
- Record sensitive mutations with `Fornacast.Audit` / `record_multi` when following existing patterns.
- Web UI: **duskmoon_phoenix** foundation controls and **fornacast_component** project compositions only. `use FornacastWeb, :html` imports `DuskmoonPhoenix.Component` and `DuskmoonPhoenix.ArtComponent`. Keep the resolved Hex and npm packages and the DuskMoon frontend dependencies on the same stable Web release. [Upstream Phoenix skill](https://github.com/duskmoon-dev/duskmoon-web/blob/main/skills/duskmoon-phoenix/SKILL.md)
- Tailwind plugin must be `@duskmoon-dev/core/plugin`. Themes already imported: `sunshine` / `moonlight`.
- Assets are built with **duskmoon_bundler** (`mix assets.build` / `mix assets.deploy`), not a hand-rolled Vite/webpack setup.
- API clients require non-empty `User-Agent`. Supported `X-GitHub-Api-Version` values: `2022-11-28` (default) and `2026-03-10`. Keep versioned serializers/validators in sync when changing response shapes.
- Git write policy for v0.1: allow create/fast-forward/tag create; **reject force-push and ref deletion**.
- Rust NIF changes belong in `git_core`’s native crate; expose them through `GitCore` / `GitCore.Native`, respecting existing limiters (`BlobLimiter`, `ScanLimiter`).

### File Naming & Formatting

- Elixir: `snake_case` files, `PascalCase` modules matching app namespaces (`FornacastWeb.*`, `FornacastAPI.*`, `ForgeRepos.*`, …).
- HEEx templates colocated under controller HTML modules / `repository_html/`.
- Migrations: timestamped under `apps/fornacast/priv/repo/migrations/`.
- Format with `mix format` (`.formatter.exs` includes LiveView HTMLFormatter + DuskmoonBundler.Formatter for `ex`/`exs`/`heex`/`js`/`ts`).
- Do not add DaisyUI, `core_components.ex`, or alternate CSS component libraries.

### Error Handling & Logging

- Prefer typed domain errors over raising in request paths.
- Controllers: web uses Phoenix error views; API uses `FornacastAPI.Error` + fallback controller patterns already in tree.
- Do not log secrets (passwords, tokens, `SECRET_KEY_BASE`, Turso auth tokens). Keep tokens out of fixtures committed to git.
- Avoid leaking private repository existence: unauthorized private repos should surface as not-found where existing code already does so—preserve that behavior.

## 5. Safety Constraints & Anti-Patterns

**Strictly avoid**

- DaisyUI / `core_components.ex` / non-DuskMoon UI kits.
- Publishing unset-up instances or documenting exposure of internal ports `4890`/`4891` as public production origins (Compose uses nginx `:4000` as the public HTTP surface).
- Force-push or ref-deletion support without an explicit product decision and tests.
- Breaking GitHub API compatibility contracts without updating versioned serializers, validators, and contract tests under `apps/fornacast_api/test/`.
- Switching DB adapter without a full recompile; mixing Turso and Postgres assumptions in the same build.
- Restoring Turso/libSQL as the default domain database, a supported release
  mode, or a required acceptance gate. Preserve PostgreSQL 17 as the default.
- Treating Concord's supported embedded Turso/VSR store as the Ecto domain
  database; these storage roles are independent.
- Committing local DB files (`*.db*`), `_build/`, `deps/`, `node_modules/`, NIF `target/`, or secrets from `.env`.
- Broad refactors unrelated to the task; keep diffs scoped and minimal.
- Implementing out-of-scope forge features (packages, CI) unless explicitly requested.
- Bypassing `Fornacast.Access` / collaborator-org role checks.

**DuskMoon gaps**

If a needed UI capability is missing from DuskMoon packages, open a GitHub issue with label `internal request` (see `CLAUDE.md`) rather than introducing a parallel component library.

**Change hygiene**

- Match existing module style, return shapes, and test placement.
- Keep [`README.md`](./README.md), [`docs/deployment.md`](./docs/deployment.md),
  `docker-compose.yml`, `.env.example`, and `config/runtime.exs` aligned when
  deployment or database behavior changes. Document PostgreSQL as the
  authoritative domain database separately from Concord's embedded config and
  LocalCAS metadata, and keep the paired PostgreSQL dump plus `fornacast-data`
  filesystem backup boundary explicit.
- Run `devenv shell -- mix format --check-formatted` and the relevant focused
  PostgreSQL tests before considering work done. For database-backed commands,
  use the devenv Unix socket and `PGPORT=55432`; do not fall back to a domain
  database file.
- For schema changes: add a migration under `fornacast`, update contexts, and cover with ExUnit.
- Prefer extending existing design docs under `docs/superpowers/` when implementing planned workstreams (API foundation, git-data, auth, UI).

## Related Docs

- Operator / deploy: [`README.md`](./README.md)
- Deployment, upgrade, backup, and restore: [`docs/deployment.md`](./docs/deployment.md)
- UI library rules: [`CLAUDE.md`](./CLAUDE.md)
- Design specs & plans: [`docs/superpowers/`](./docs/superpowers/)

## Agent Note

Agent Note project: fornacast

Use the shared `agent-note` skill for reviewer-first project engineering knowledge.
Before substantial design or debugging, recall relevant project notes.
At accepted decisions, significant implementation boundaries, or reproducible
blocker handoffs, evaluate durable findings and create/update notes only when the
skill's quality gate passes. For meaningful implementations, maintain a coherent
human-reviewable explanation of architecture, design rationale, actual behavior,
verification and limits; do not save a separate task-status note after each fix. This authorizes scoped capture, not whole-project curation or deletion.
No note is required for an ordinary completed task.
Contributors return candidates; the coordinating agent writes shared notes.
Apply recalled guidance only after checking its sources and target-version scope.
If the skill or MCP is unavailable, report the limitation without claiming a write.
