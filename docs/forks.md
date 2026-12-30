# Local forks and pull requests

## Contributing from a fork

1. Sign in and open **Fork** on the source repository’s Code page. Choose your personal account or an organization you can manage. Enter an unused repository name.
2. Push your changes to a branch in the new repository.
3. Open a pull request on the target repository. Enter the fork branch as `owner:branch` if both repositories have the same name. For a renamed fork use `owner/repository:branch`. The fork branch overrides the local head selector.
4. Choose the target branch and select **Compare branches**. The preview retains your title and body. Create the pull request to share the comparison.
5. Review the commits and files on the target. If the contributor pushes another commit, reload the pull request before merging. Clients should send the reviewed `sha` when merging to detect a stale review.

The source and target may use the same branch name. A local fork and its parent, a fork and the original repository, and two forks with a common original repository share a network. An unrelated repository with the same name or commit history does not join this network.

## REST API

The [Fornacast collaboration OpenAPI extension](../apps/fornacast_api/priv/openapi/fornacast-collaboration-v0.13.0.json) describes fork, commit, file, review, line comment and branch protection operations. It supplements the five pinned GitHub Enterprise Server slices.

Both supported API versions, `2022-11-28` and `2026-03-10`, expose these operations under `/api/v3`.

| Operation | Behavior |
| --- | --- |
| `POST /repos/{owner}/{repo}/forks` | Accepts an empty body or an object with optional `organization`, `name`, and boolean `default_branch_only`. The default destination is the authenticated user. Returns 202 after local publication. |
| `GET /repos/{owner}/{repo}/forks` | Lists readable direct forks. Accepts `sort=newest` (default) or `oldest`, `page`, and `per_page` from 1 to 100. |
| `GET /repos/{owner}/{repo}` | Includes `fork`, `forks_count`, and, when readable, the direct `parent` and original `source`. |
| `POST /repos/{owner}/{repo}/pulls` | Use the destination repository in the path. Supply `title`, `base`, and `head` as `owner:branch`. Supply `head_repo` for a fork with a different name. |
| `GET /repos/{owner}/{repo}/pulls/{number}/commits` | Lists the commits proposed by the fork. |
| `GET /repos/{owner}/{repo}/pulls/{number}/files` | Lists changes relative to the common ancestor. |
| `PUT /repos/{owner}/{repo}/pulls/{number}/merge` | Accepts the expected `sha` and supports merge commits. A mismatched SHA returns 409. |

Fork creation follows normal repository mutation token scopes and destination ownership checks. The server resolves both repositories locally. Client-provided filesystem paths, repository IDs, and remote URLs are never used as source identities.

## Access and storage

A signed-in reader may fork a public repository. A private source requires administrator access to that repository. The fork inherits its source visibility, and its visibility cannot be changed independently. Forks have separate permissions. The operation copies Git branches and tags, with an option to copy only the default branch. It does not copy settings, collaborators, issues, reviews, mirror bindings or tokens.

Cross-repository pull requests require two public repositories in the same local fork network. The contributor must be able to write to the head repository and read the target. The merger needs write access to the target and must satisfy its review and branch rules. A private fork can be used independently. It cannot submit a cross-repository pull request.

Creating a fork uses a bounded local Git transfer into fresh bare storage. The database publishes the repository and its ancestry together after a successful copy and a fresh authorization check. A full fork shares already published, reachable LFS object associations. Default-branch-only copies do not inherit repository-wide LFS associations.

For comparisons the native Git layer copies missing objects under the target’s write lock and verifies the head again. It does not add a branch or remote to the target. A merge changes only the target branch and uses the existing compare-and-swap and recovery path. Completed merges retain their original comparison even when either branch moves.
