defmodule FornacastAPI.Router do
  use FornacastAPI, :router

  pipeline :api_context do
    plug FornacastAPI.Plugs.UserAgent
    plug FornacastAPI.Plugs.APIVersion
    plug FornacastAPI.Plugs.MediaType
    plug FornacastAPI.Plugs.Authentication
    plug FornacastAPI.Plugs.RateLimit
  end

  pipeline :graphql do
    plug FornacastAPI.Plugs.UserAgent
    plug FornacastAPI.Plugs.Authentication
    plug FornacastAPI.Plugs.RateLimit
    plug FornacastAPI.GraphQL.Context

    plug Plug.Parsers,
      parsers: [:urlencoded, :multipart, :json],
      pass: ["*/*"],
      json_decoder: Formata.JSON
  end

  pipeline :github_webhook do
    plug FornacastAPI.Plugs.GitHubWebhookRequest
  end

  scope "/", FornacastAPI do
    get "/health", HealthController, :show
    get "/.well-known/fornacast", WellKnownController, :fornacast
  end

  scope "/api" do
    pipe_through :graphql

    forward "/graphql", Absinthe.Plug,
      schema: FornacastAPI.GraphQL.Schema,
      json_codec: Formata.JSON
  end

  scope "/api/webhooks", FornacastAPI do
    pipe_through :github_webhook

    post "/github", GitHubWebhookController, :create
  end

  scope "/api/v3", FornacastAPI do
    pipe_through :api_context

    get "/versions", MetaController, :versions
    get "/rate_limit", MetaController, :rate_limit
    get "/user/repos", RepositoryController, :for_authenticated_user
    post "/user/repos", RepositoryController, :create_for_authenticated_user
    get "/user/orgs", OrganizationController, :for_authenticated_user
    get "/user", UserController, :authenticated
    get "/users/:username/repos", RepositoryController, :for_user
    get "/users/:username", UserController, :show
    get "/orgs/:org/repos", RepositoryController, :for_organization
    post "/orgs/:org/repos", RepositoryController, :create_for_organization
    get "/orgs/:org", OrganizationController, :show
    patch "/orgs/:org", OrganizationController, :update
    post "/admin/organizations", OrganizationController, :create
    get "/repos/:owner/:repo", RepositoryController, :show
    patch "/repos/:owner/:repo", RepositoryController, :update

    get "/repos/:owner/:repo/forks", RepositoryController, :forks
    post "/repos/:owner/:repo/forks", RepositoryController, :fork
    get "/repos/:owner/:repo/branches", GitDataController, :branches
    get "/repos/:owner/:repo/branches/:branch/protection", ReviewController, :protection
    put "/repos/:owner/:repo/branches/:branch/protection", ReviewController, :protection
    delete "/repos/:owner/:repo/branches/:branch/protection", ReviewController, :protection
    get "/repos/:owner/:repo/branches/*branch", GitDataController, :branch
    get "/repos/:owner/:repo/git/ref/*ref", GitDataController, :ref
    post "/repos/:owner/:repo/git/refs", GitDataController, :create_ref
    patch "/repos/:owner/:repo/git/refs/*ref", GitDataController, :update_ref
    get "/repos/:owner/:repo/commits", GitDataController, :commits
    get "/repos/:owner/:repo/commits/*ref", GitDataController, :commit
    get "/repos/:owner/:repo/contents/*path", GitDataController, :content
    put "/repos/:owner/:repo/contents/*path", GitDataController, :put_content
    delete "/repos/:owner/:repo/contents/*path", GitDataController, :delete_content

    patch "/repos/:owner/:repo/issues/comments/:comment_id", IssueCommentController, :update
    delete "/repos/:owner/:repo/issues/comments/:comment_id", IssueCommentController, :delete
    get "/repos/:owner/:repo/issues", IssueController, :index
    post "/repos/:owner/:repo/issues", IssueController, :create
    get "/repos/:owner/:repo/issues/:issue_number", IssueController, :show
    patch "/repos/:owner/:repo/issues/:issue_number", IssueController, :update

    get "/repos/:owner/:repo/pulls", PullController, :index
    post "/repos/:owner/:repo/pulls", PullController, :create
    get "/repos/:owner/:repo/pulls/:pull_number/commits", PullController, :commits
    get "/repos/:owner/:repo/pulls/:pull_number/files", PullController, :files
    get "/repos/:owner/:repo/pulls/:pull_number/reviews", ReviewController, :reviews
    post "/repos/:owner/:repo/pulls/:pull_number/reviews", ReviewController, :review
    get "/repos/:owner/:repo/pulls/:pull_number/comments", ReviewController, :comments
    post "/repos/:owner/:repo/pulls/:pull_number/comments", ReviewController, :comment
    get "/repos/:owner/:repo/pulls/:pull_number/merge", PullMergeController, :check
    put "/repos/:owner/:repo/pulls/:pull_number/merge", PullMergeController, :merge
    get "/repos/:owner/:repo/pulls/:pull_number", PullController, :show
    patch "/repos/:owner/:repo/pulls/:pull_number", PullController, :update

    get "/repos/:owner/:repo/releases/:release_id/assets", ReleaseAssetController, :index

    get "/repos/:owner/:repo/releases/assets/:asset_id/download",
        ReleaseAssetController,
        :download

    get "/repos/:owner/:repo/releases/assets/:asset_id", ReleaseAssetController, :show
    patch "/repos/:owner/:repo/releases/assets/:asset_id", ReleaseAssetController, :update
    delete "/repos/:owner/:repo/releases/assets/:asset_id", ReleaseAssetController, :delete

    get "/repos/:owner/:repo/releases/:release_id/archives/:format",
        ReleaseAssetController,
        :archive

    post "/repos/:owner/:repo/releases/generate-notes", ReleaseController, :generate_notes

    get "/repos/:owner/:repo/releases/latest", ReleaseController, :latest
    get "/repos/:owner/:repo/releases/tags/:tag", ReleaseController, :by_tag
    get "/repos/:owner/:repo/releases", ReleaseController, :index
    post "/repos/:owner/:repo/releases", ReleaseController, :create
    get "/repos/:owner/:repo/releases/:release_id", ReleaseController, :show
    patch "/repos/:owner/:repo/releases/:release_id", ReleaseController, :update
    delete "/repos/:owner/:repo/releases/:release_id", ReleaseController, :delete

    get "/repos/:owner/:repo/issues/:issue_number/comments", IssueCommentController, :index
    post "/repos/:owner/:repo/issues/:issue_number/comments", IssueCommentController, :create
    match :*, "/*path", FallbackController, :not_found
  end

  scope "/api/uploads", FornacastAPI do
    pipe_through :api_context

    post "/repos/:owner/:repo/releases/:release_id/assets", ReleaseAssetController, :create

    match :*, "/*path", FallbackController, :not_found
  end
end
