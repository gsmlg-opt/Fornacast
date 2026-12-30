# Organization metadata synchronization

Starting with v0.11.0, manual and scheduled organization syncs refresh metadata
on bound repositories after Git and LFS complete. This pass reads from GitHub
and writes to Fornacast. It uses the organization source's existing credentials
and visibility rules. A permanent PAT Git mirror remains the sole Git writer
for its repository. GitHub App synchronization keeps its own policy.

Run the normal database migrations before starting the updated workers.
Migration `20261230011000` adds `organization_github_metadata`. The first
successful observation links prior imports by their stored GitHub repository
and object IDs. The sync keeps the original import records intact.

## Coverage

| Resource | Fields and conditions |
| --- | --- |
| Issue | Title, body, state and state reason. A new issue requires an unused local issue number matching its GitHub number. |
| Pull request | Title, body, state, state reason, draft flag, base and head refs and commits. Fornacast allocates a local number and records the GitHub number separately. |
| Release | Tag, target, title, body, draft and prerelease flags and publication time. A local tag must match the observed remote tag. |

New repositories still use the full initial import pipeline. Refresh leaves
release assets, comments, reviews, labels, assignees and milestones alone.
Missing entries never trigger deletion. The worker reads the paginated issue
and release lists and requests details for each pull request. Large histories
can consume substantial API quota even when nothing changed.

Same-repository pulls require both refs to match the Git observations.
Cross-repository pulls validate the base and retain the external head as
metadata. Closed historical pulls without usable refs are skipped when
unbound. An already bound pull with a missing ref raises a conflict. The
worker never performs a merge, changes an existing pull's merge state or
writes an immutable release.

## Recovery and conflicts

Each successful object write commits together with its identity, version,
fingerprint and domain events. Replaying a completed observation leaves the
domain version unchanged. If an API request fails, committed objects remain
available and the normal queue retry can safely repeat the pass.

Open the synchronization task from the organization's GitHub settings.
A repository marked `metadata_conflict` retains its completed Git/LFS work
and other successful metadata changes. The task lists up to 100 unresolved
objects last observed in that run. The list changes when a later run
reconciles an object. It contains IDs and reason codes, without provider
payloads or credentials.

- For `local_change`, compare the local and GitHub versions. Reconcile the
  fields manually and sync again. Matching content clears the conflict.
- For `deleted_branch`, `tag_unconfirmed` or `source_drift`, check the
  remote and local refs and the mirror's confirmation state before retrying.
- For `namespace_collision`, `identity_changed` or `local_deleted`, check
  the original mapping and local resource. The worker does not rebind an
  unrelated object by name or overwrite a reused number.
- For `stale_remote_observation`, retry once GitHub returns the current
  revision. Merge and immutability restrictions still apply on retry.

A recorded conflict ends the affected repository task. Run another sync
after correcting the cause, or allow the next scheduled refresh to recheck it.
