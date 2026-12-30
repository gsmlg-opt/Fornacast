# Pull reviews and branch protection

Migrate the database before enabling v0.12.0. Existing branches are unprotected.
From a pull conversation, a repository administrator can protect its base branch.
Rules match one exact branch. Zero requires a pull request. Values 1–6 also
require that many different approving writers. Administrators follow the same
rules when pushing or merging.

Review from the conversation or use **Files changed → Comment on a line**.
The server validates an inline comment against a visible hunk on the selected
diff page. Binary and undisplayed lines cannot be reviewed. Comments remain
attached to the submitted commit. The last decision by each active writer
counts for the current head SHA and target ref. The author cannot vote.
A request for changes blocks protected merges until replaced by that writer
or superseded by a new head. General comments do not change votes.

## REST API

Under `/api/v3/repos/{owner}/{repo}` both API versions support the following.

- GET or POST `pulls/{number}/reviews` with event COMMENT, APPROVE or
  REQUEST_CHANGES. Supply commit_id to reject a stale head and body for prose.
  A review can contain up to 50 comments with path, line, side (LEFT or RIGHT)
  and body. diff_page defaults to 1 and uses 100 files per page.
- GET or POST `pulls/{number}/comments` for inline comments. The POST accepts
  one comment plus commit_id and diff_page. Both lists use page and per_page.
- GET, PUT or DELETE `branches/{branch}/protection`. PUT requires
  `required_pull_request_reviews.required_approving_review_count`. Stale
  dismissal and admin enforcement are always enabled. Unsupported policies
  are rejected. Status checks, glob rules and pending reviews are outside
  this API subset.

The rule applies to local HTTP and SSH pushes (all refs in a request are
checked before writing), the Git and contents APIs, and local and coordinated
pull merges. Upstream import and mirror reconciliation are administrative
replication paths. Apply upstream protection on GitHub as well when using
those paths. Rule changes and review submissions emit audit records.
