defmodule FornacastWeb.Router do
  use FornacastWeb, :router

  pipeline :browser do
    plug :accepts, ["html"]
    plug :fetch_session
    plug :protect_from_forgery
    plug :put_secure_browser_headers
    plug FornacastWeb.Plugs.RequireSetup
    plug FornacastWeb.Plugs.CurrentUser
  end

  pipeline :setup do
    plug :accepts, ["html"]
    plug :fetch_session
    plug :protect_from_forgery
    plug :put_secure_browser_headers
  end

  pipeline :sync_status do
    plug :accepts, ["json"]
    plug :fetch_session
    plug :protect_from_forgery
    plug :put_secure_browser_headers
    plug FornacastWeb.Plugs.RequireSetup
    plug FornacastWeb.Plugs.CurrentUser
  end

  pipeline :authenticated do
    plug FornacastWeb.Plugs.RequireUser
  end

  pipeline :admin do
    plug FornacastWeb.Plugs.RequireAdmin
  end

  pipeline :private_no_store do
    plug :put_private_no_store
  end

  scope "/", FornacastWeb do
    get "/health", HealthController, :show

    post "/:owner/:repo_dot_git/info/lfs/objects/batch", GitLFSController, :batch
    get "/:owner/:repo_dot_git/info/lfs/objects/:oid", GitLFSController, :download
    put "/:owner/:repo_dot_git/info/lfs/objects/:oid", GitLFSController, :upload
    post "/:owner/:repo_dot_git/info/lfs/objects/:oid/verify", GitLFSController, :verify

    get "/:owner/:repo_dot_git/info/refs", GitHTTPController, :info_refs
    post "/:owner/:repo_dot_git/git-upload-pack", GitHTTPController, :upload_pack
    post "/:owner/:repo_dot_git/git-receive-pack", GitHTTPController, :receive_pack
  end

  scope "/", FornacastWeb do
    pipe_through [:private_no_store, :sync_status]

    get "/organizations/:organization/settings/github/runs/:run_id/status",
        OrganizationPATSettingsController,
        :run_status

    post "/settings/github/device/:attempt_id/poll", GitHubDeviceController, :poll

    post "/organizations/:organization/settings/github/device/:attempt_id/poll",
         OrganizationGitHubDeviceController,
         :poll
  end

  scope "/", FornacastWeb do
    pipe_through :setup

    get "/setup", SetupController, :new
    post "/setup", SetupController, :create
  end

  scope "/", FornacastWeb do
    pipe_through :browser

    get "/login", SessionController, :new
    post "/login", SessionController, :create
    delete "/logout", SessionController, :delete
  end

  scope "/-/admin", FornacastWeb do
    pipe_through [:private_no_store, :browser, :authenticated, :admin]

    get "/", AdminJobsController, :index
    get "/jobs", AdminJobsController, :jobs
  end

  scope "/", FornacastWeb do
    pipe_through [:private_no_store, :browser, :authenticated]

    get "/organizations/:organization/settings", OrganizationSettingsController, :index
    patch "/organizations/:organization_slug/settings", OrganizationSettingsController, :update

    get "/organizations/:organization/settings/github", OrganizationGitHubDeviceController, :index

    get "/organizations/:organization/settings/github/connection",
        OrganizationGitHubDeviceController,
        :connection

    get "/organizations/:organization/settings/github/device",
        OrganizationGitHubDeviceController,
        :connection

    post "/organizations/:organization/settings/github/device",
         OrganizationGitHubDeviceController,
         :create

    post "/organizations/:organization/settings/github/device/:attempt_id/cancel",
         OrganizationGitHubDeviceController,
         :cancel

    post "/organizations/:organization/settings/github/connection/bind",
         OrganizationGitHubDeviceController,
         :bind

    post "/organizations/:organization/settings/github/connection/activate",
         OrganizationGitHubDeviceController,
         :activate

    post "/organizations/:organization/settings/github/connection/disconnect",
         OrganizationGitHubDeviceController,
         :disconnect

    get "/organizations/:organization/settings/github/legacy",
        OrganizationPATSettingsController,
        :index

    get "/organizations/:organization/settings/github/public",
        OrganizationPublicSyncController,
        :index

    patch "/organizations/:organization/settings/github/public",
          OrganizationPublicSyncController,
          :save

    post "/organizations/:organization/settings/github/public/sync",
         OrganizationPublicSyncController,
         :sync

    get "/organizations/:organization/settings/github/runs",
        OrganizationPATSettingsController,
        :runs

    get "/organizations/:organization/settings/github/runs/:run_id",
        OrganizationPATSettingsController,
        :run

    patch "/organizations/:organization/settings/github/pat",
          OrganizationPATSettingsController,
          :save

    post "/organizations/:organization/settings/github/pat/check",
         OrganizationPATSettingsController,
         :check

    get "/organizations/:organization/settings/github/repositories",
        OrganizationPATSettingsController,
        :repositories

    patch "/organizations/:organization/settings/github/repositories",
          OrganizationPATSettingsController,
          :selection

    post "/organizations/:organization/settings/github/repositories/refresh",
         OrganizationPATSettingsController,
         :refresh

    post "/organizations/:organization/settings/github/repositories/mirror",
         OrganizationPATSettingsController,
         :git_mirror

    post "/organizations/:organization/settings/github/sync",
         OrganizationPATSettingsController,
         :sync_now

    post "/organizations/:organization/settings/github/pat/pause",
         OrganizationPATSettingsController,
         :pause

    post "/organizations/:organization/settings/github/pat/resume",
         OrganizationPATSettingsController,
         :resume

    get "/organizations/:organization/settings/github/app",
        OrganizationGitHubDeviceController,
        :connection

    get "/organizations/:organization/settings/github/app/advanced",
        OrganizationGitHubSettingsController,
        :index

    post "/organizations/:organization/settings/github/install",
         OrganizationGitHubSettingsController,
         :install

    get "/organizations/:organization/settings/github/callback",
        OrganizationGitHubSettingsController,
        :callback

    patch "/organizations/:organization/settings/github",
          OrganizationGitHubSettingsController,
          :update

    post "/organizations/:organization/settings/github/bootstrap",
         OrganizationGitHubSettingsController,
         :bootstrap

    post "/organizations/:organization/settings/github/reconcile",
         OrganizationGitHubSettingsController,
         :reconcile

    post "/organizations/:organization/settings/github/pause",
         OrganizationGitHubSettingsController,
         :pause

    post "/organizations/:organization/settings/github/resume",
         OrganizationGitHubSettingsController,
         :resume

    delete "/organizations/:organization/settings/github",
           OrganizationGitHubSettingsController,
           :delete

    get "/organizations/:organization/settings/github/conflicts",
        OrganizationGitHubSettingsController,
        :conflicts

    patch "/organizations/:organization/settings/github/conflicts/:conflict_id",
          OrganizationGitHubSettingsController,
          :resolve_pull_merge_conflict

    patch "/organizations/:organization/settings/github/conflicts/:conflict_id/repository-metadata",
          OrganizationGitHubSettingsController,
          :resolve_repository_metadata_conflict

    get "/settings/appearance", SettingsController, :appearance
    patch "/settings/appearance", SettingsController, :update_appearance

    get "/settings/github", GitHubSettingsController, :index
    get "/settings/github/device", GitHubSettingsController, :organizations
    get "/settings/github/organizations", GitHubSettingsController, :organizations
    get "/settings/github/device/legacy", GitHubSettingsController, :device
    get "/settings/github/link", GitHubSettingsController, :link
    post "/settings/github/device", GitHubDeviceController, :create
    post "/settings/github/device/:attempt_id/cancel", GitHubDeviceController, :cancel
    post "/settings/github", GitHubSettingsController, :create
    post "/settings/github/:identity_id/reverify", GitHubSettingsController, :reverify
    put "/settings/github/:identity_id/credential", GitHubSettingsController, :replace

    delete "/settings/github/:identity_id/credential",
           GitHubSettingsController,
           :delete_credential

    delete "/settings/github/:identity_id", GitHubSettingsController, :unlink

    get "/repos/import", ImportController, :repository_new
    post "/repos/import/discover", ImportController, :repository_discover
    get "/organizations/import", ImportController, :organization_new
    get "/organizations/import/public", OrganizationImportController, :public
    post "/organizations/import/public", OrganizationImportController, :discover
    get "/organizations/import/app", OrganizationImportController, :app
    post "/organizations/import/app", OrganizationImportController, :connect
    post "/organizations/import/discover", ImportController, :organization_discover
    get "/imports/:id", ImportController, :show
    get "/imports/:id/status", ImportStatusController, :show
    get "/imports/:id/conflicts", ImportController, :conflicts
    patch "/imports/:id/conflicts", ImportController, :resolve_conflicts
    get "/imports/:id/review", ImportController, :review
    post "/imports/:id/start", ImportController, :start
    post "/imports/:id/cancel", ImportController, :cancel
    post "/imports/:id/retry", ImportController, :retry
    post "/imports/:id/credential", ImportController, :credential
    get "/imports/:id/report", ImportController, :report
    patch "/imports/:id/destination", ImportController, :destination
    patch "/imports/:id/selection", ImportController, :selection
  end

  scope "/", FornacastWeb do
    pipe_through [:browser, :authenticated]

    get "/", DashboardController, :index
    get "/issues", WorkbenchController, :issues
    get "/pulls", WorkbenchController, :pull_requests
    get "/ssh-keys", SSHKeyController, :index
    post "/ssh-keys", SSHKeyController, :create
    delete "/ssh-keys/:id", SSHKeyController, :delete
    get "/settings", SettingsController, :index
    get "/settings/ssh-keys", SSHKeyController, :index
    post "/settings/ssh-keys", SSHKeyController, :create
    delete "/settings/ssh-keys/:id", SSHKeyController, :delete
    get "/settings/api-keys", APIKeyController, :index
    post "/settings/api-keys", APIKeyController, :create
    delete "/settings/api-keys/:id", APIKeyController, :delete
    get "/organizations/new", OrganizationController, :new
    post "/organizations", OrganizationController, :create

    get "/repos/new", RepositoryController, :new
    post "/repos", RepositoryController, :create
    post "/:owner/:repo/forks", RepositoryController, :fork

    get "/:owner", OrganizationController, :show
  end

  scope "/", FornacastWeb do
    pipe_through :browser

    get "/:owner/:repo/issues", IssueController, :index
    get "/:owner/:repo/issues/new", IssueController, :new
    post "/:owner/:repo/issues", IssueController, :create
    get "/:owner/:repo/issues/:number/edit", IssueController, :edit
    patch "/:owner/:repo/issues/:number", IssueController, :update
    post "/:owner/:repo/issues/:number/comments", IssueController, :comment
    patch "/:owner/:repo/issues/:number/comments/:id", IssueController, :update_comment
    delete "/:owner/:repo/issues/:number/comments/:id", IssueController, :delete_comment
    patch "/:owner/:repo/issues/:number/state", IssueController, :state
    get "/:owner/:repo/issues/:number", IssueController, :show
    get "/:owner/:repo/pulls", PullRequestController, :index
    get "/:owner/:repo/pulls/new", PullRequestController, :new
    post "/:owner/:repo/pulls", PullRequestController, :create
    get "/:owner/:repo/pulls/:number/commits", PullRequestController, :commits
    get "/:owner/:repo/pulls/:number/files", PullRequestController, :files
    patch "/:owner/:repo/pulls/:number/state", PullRequestController, :state
    post "/:owner/:repo/pulls/:number/reviews", PullRequestController, :review
    post "/:owner/:repo/pulls/:number/protection", PullRequestController, :protection
    post "/:owner/:repo/pulls/:number/merge", PullRequestController, :merge
    get "/:owner/:repo/pulls/:number", PullRequestController, :show
    get "/:owner/:repo/releases/assets/:asset_id/download", ReleaseAssetController, :download
    get "/:owner/:repo/releases/:release_id/archives/:format", ReleaseAssetController, :archive
    get "/:owner/:repo/releases", ReleaseController, :index
    get "/:owner/:repo/releases/new", ReleaseController, :new
    post "/:owner/:repo/releases", ReleaseController, :create
    get "/:owner/:repo/releases/tag/:tag", ReleaseController, :show_tag
    get "/:owner/:repo/releases/:id/edit", ReleaseController, :edit
    patch "/:owner/:repo/releases/:id", ReleaseController, :update
    delete "/:owner/:repo/releases/:id", ReleaseController, :delete
    get "/:owner/:repo/releases/:id", ReleaseController, :show
    get "/:owner/:repo", RepositoryController, :show
    get "/:owner/:repo/branches", RepositoryController, :branches
    get "/:owner/:repo/tags", RepositoryController, :tags
    get "/:owner/:repo/commits/:ref", RepositoryController, :commits
    get "/:owner/:repo/commits/*ref", RepositoryController, :commits
    get "/:owner/:repo/commit/:sha", RepositoryController, :commit
    get "/:owner/:repo/search", RepositoryController, :search
    get "/:owner/:repo/src/*segments", RepositoryController, :src
    get "/:owner/:repo/raw/*segments", RepositoryController, :raw
  end

  defp put_private_no_store(conn, _opts) do
    conn
    |> put_resp_header("cache-control", "private, no-store")
    |> put_resp_header("pragma", "no-cache")
  end
end
