defmodule ForgeImports.OrganizationMetadataSyncTest do
  use ExUnit.Case, async: false

  alias ForgeImports.{
    OrganizationPatSettings,
    PatSyncQueries,
    PatSyncRepositoryResult,
    PatSyncWorker
  }

  alias ForgeImports.GitHub.MetadataState
  alias ForgeImports.TestSupport.FakeGitHub
  alias ForgeIssues.Issue
  alias ForgePulls.PullRequest
  alias ForgeReleases.Release
  alias Fornacast.Repo

  @moduletag :tmp_dir
  @repository_id 1_296_269
  @full_name "octocat/Hello-World"
  setup {Req.Test, :verify_on_exit!}

  setup %{tmp_dir: tmp_dir} do
    :ok = Ecto.Adapters.SQL.Sandbox.checkout(Repo)
    Ecto.Adapters.SQL.Sandbox.mode(Repo, {:shared, self()})
    root = Application.fetch_env!(:fornacast, :repo_storage_root)
    Application.put_env(:fornacast, :repo_storage_root, tmp_dir)
    on_exit(fn -> Application.put_env(:fornacast, :repo_storage_root, root) end)
    n = System.unique_integer([:positive])

    owner =
      Repo.insert!(%ForgeAccounts.User{
        username: "metadata#{n}",
        email: "metadata#{n}@test.local",
        password_hash: "unused"
      })

    {:ok, org} = ForgeAccounts.create_organization(owner, %{username: "orgmetadata#{n}"})

    {:ok, account} =
      ForgeAccounts.save_github_account(
        owner,
        %{github_user_id: n + 3_000_000, login: "owner#{n}", avatar_url: nil, profile_url: nil},
        "github_pat_metadata_worker_test",
        %{}
      )

    {:ok, config} =
      ForgeMirrors.PatSettings.save(
        owner,
        org.id,
        %{
          "owner_user_id" => to_string(owner.id),
          "github_identity_id" => to_string(account.identity_id),
          "github_organization" => "octocat",
          "enabled" => "true",
          "lock_version" => "1"
        },
        %{}
      )

    {:ok, run} = OrganizationPatSettings.sync(owner, org.id, to_string(config.lock_version), %{})

    {:ok, repository} =
      ForgeRepos.create_repository(org, %{name: "hello-world", slug: "hello-world"})

    path = ForgeRepos.absolute_storage_path(repository)
    tree = git!(path, ["hash-object", "-t", "tree", "-w", "/dev/null"])
    base = git!(path, ["commit-tree", tree, "-m", "base"])
    head = git!(path, ["commit-tree", tree, "-p", base, "-m", "head"])
    refs = %{"refs/heads/main" => base, "refs/heads/feature" => head, "refs/tags/v1" => base}
    for {ref, oid} <- refs, do: git!(path, ["update-ref", ref, oid])

    row =
      Repo.insert!(%PatSyncRepositoryResult{
        pat_sync_run_id: run.id,
        item_key: "108",
        data: %{
          "mode" => "update",
          "status" => "pending",
          "repository_id" => repository.id,
          "generation" => repository.generation,
          "source_full_name" => @full_name,
          "github_repository_id" => @repository_id
        }
      })

    %{run: run, owner: owner, org: org, repository: repository, row: row, refs: refs}
  end

  test "queued update creates, replays and refreshes issue, pull and release metadata", c do
    assert :ok = sync(c, "first")
    issue = Repo.get_by!(Issue, repository_id: c.repository.id, kind: :issue)
    pull = Repo.get_by!(PullRequest, repository_id: c.repository.id)
    release = Repo.get_by!(Release, repository_id: c.repository.id)
    assert issue.title == "Issue first"
    assert Repo.get!(Issue, pull.issue_id).title == "Pull first"
    assert release.name == "Release first"
    assert release.tag_name == "v1"
    assert :ok = sync(c, "first")
    assert Repo.reload!(issue).sync_version == 1
    assert Repo.get!(Issue, pull.issue_id).sync_version == 1
    assert Repo.reload!(release).sync_version == 1
    assert :ok = sync(c, "second")
    assert Repo.reload!(issue).title == "Issue second"
    assert Repo.get!(Issue, pull.issue_id).title == "Pull second"
    assert Repo.reload!(release).name == "Release second"
    assert Repo.reload!(issue).sync_version == 2
    assert Repo.reload!(release).sync_version == 2

    assert Repo.get_by!(MetadataState, repository_id: c.repository.id, kind: :pull).local_id ==
             pull.id
  end

  test "local edit survives and does not block other objects, conflict clears on convergence",
       c do
    assert :ok = sync(c, "first")
    issue = Repo.get_by!(Issue, repository_id: c.repository.id, kind: :issue)
    Repo.update!(Issue.update_changeset(issue, %{title: "Issue third"}))
    assert {:error, :metadata_conflict} = sync(c, "second")
    assert Repo.reload!(issue).title == "Issue third"
    assert Repo.get_by!(Release, repository_id: c.repository.id).name == "Release second"
    assert {:ok, view} = PatSyncQueries.get_run(c.owner, c.org.id, c.run.id)

    assert [%{"kind" => "issue", "github_number" => 3, "reason" => "local_change"}] =
             view["metadata_conflicts"]

    assert :ok = sync(c, "third")
    assert Repo.reload!(issue).sync_version == 2
    assert {:ok, view} = PatSyncQueries.get_run(c.owner, c.org.id, c.run.id)
    assert view["metadata_conflicts"] == []
  end

  test "missing remote tag leaves the local tag in place and blocks release creation", c do
    assert {:error, :metadata_conflict} = sync(c, "first", Map.delete(c.refs, "refs/tags/v1"))
    refute Repo.get_by(Release, repository_id: c.repository.id)

    assert Repo.get_by!(MetadataState, repository_id: c.repository.id, kind: :release).conflict ==
             "tag_unconfirmed"

    assert :ok = sync(c, "first")
    assert Repo.get_by!(Release, repository_id: c.repository.id).name == "Release first"
  end

  test "bootstrap mappings are adopted without duplicating imported issues or releases", c do
    stub =
      FakeGitHub.start!(%{
        organization: %{"id" => 1, "login" => "octocat"},
        repos: [provider_repo(c, "first")]
      })

    assert :pending =
             PatSyncWorker.perform(c.run.id,
               discovery_options: [
                 dispatch: :inline,
                 client_options: Keyword.delete(FakeGitHub.client_opts(stub), :gate_key)
               ]
             )

    item =
      Repo.get_by!(ForgeImports.RepositoryItem, import_run_id: Repo.reload!(c.run).import_run_id)

    assert :ok = sync(c, "first")

    for {kind, type} <- [issue: "ForgeIssues.Issue", release: "ForgeReleases.Release"] do
      state = Repo.get_by!(MetadataState, repository_id: c.repository.id, kind: kind)

      Repo.insert!(%ForgeImports.ObjectMapping{
        repository_item_id: item.id,
        hidden_repository_id: c.repository.id,
        github_repository_id: @repository_id,
        object_kind: to_string(kind),
        github_object_id: state.github_id,
        local_resource_type: type,
        local_resource_id: state.local_id
      })

      Repo.delete!(state)
    end

    assert :ok = sync(c, "second")

    assert Repo.get_by!(Issue, repository_id: c.repository.id, kind: :issue).title ==
             "Issue second"

    assert Repo.get_by!(Release, repository_id: c.repository.id).name == "Release second"
  end

  test "a tracked pull losing its source branch is reported even after closing", c do
    assert :ok = sync(c, "first")

    assert {:error, :metadata_conflict} =
             sync(c, "second", Map.delete(c.refs, "refs/heads/feature"), fn repo ->
               [paired, issue] = repo.issues
               [pull] = repo.pulls

               %{
                 repo
                 | issues: [Map.put(paired, "state", "closed"), issue],
                   pulls: [Map.put(pull, "state", "closed")]
               }
             end)

    assert Repo.get_by!(MetadataState, repository_id: c.repository.id, kind: :pull).conflict ==
             "deleted_branch"

    pull = Repo.get_by!(PullRequest, repository_id: c.repository.id)
    assert Repo.get!(Issue, pull.issue_id).state == :open
    assert Repo.get_by!(Release, repository_id: c.repository.id).name == "Release second"
  end

  test "older observations and absent inventory never overwrite or delete newer metadata", c do
    assert :ok = sync(c, "second")
    assert {:error, :metadata_conflict} = sync(c, "first")

    assert Repo.get_by!(Issue, repository_id: c.repository.id, kind: :issue).title ==
             "Issue second"

    assert Repo.get_by!(MetadataState, repository_id: c.repository.id, kind: :issue).conflict ==
             "stale_remote_observation"

    assert :ok = sync(c, "second")
    assert :ok = sync(c, "third", nil, &%{&1 | issues: [], releases: []})
    assert Repo.get_by!(Release, repository_id: c.repository.id).name == "Release second"
    assert Repo.get_by!(PullRequest, repository_id: c.repository.id)
  end

  defp sync(c, suffix, refs \\ nil, change \\ &Function.identity/1) do
    stub = FakeGitHub.start!(%{repos: [change.(provider_repo(c, suffix))]})
    Repo.update!(Ecto.Changeset.change(Repo.reload!(c.row), state: "pending", finished_at: nil))

    PatSyncWorker.perform_repository(c.row.id,
      repository_options: [
        client_options: Keyword.delete(FakeGitHub.client_opts(stub), :gate_key),
        lookup_repository: fn _, "octocat", "Hello-World", _ ->
          {:ok, %{id: @repository_id, owner_login: "octocat"}}
        end,
        fetch_refs: fn _, _, _ ->
          {:ok,
           Enum.map(refs || c.refs, fn {ref, oid} ->
             %GitCore.Remote.ObservedRef{ref: ref, oid: oid}
           end)}
        end
      ]
    )
  end

  defp provider_repo(c, suffix) do
    updated =
      %{
        "first" => "2025-02-03T00:00:00Z",
        "second" => "2025-02-04T00:00:00Z",
        "third" => "2025-02-05T00:00:00Z"
      }[suffix]

    issue =
      hd(FakeGitHub.fixture!("issues_page.json"))
      |> Map.merge(%{
        "number" => 3,
        "title" => "Issue #{suffix}",
        "updated_at" => updated
      })

    pull =
      FakeGitHub.fixture!("pull_same_repo.json")
      |> Map.merge(%{
        "node_id" => "PR_701",
        "title" => "Pull #{suffix}",
        "state" => "open",
        "merged" => false,
        "merge_commit_sha" => nil,
        "merged_at" => nil,
        "merged_by" => nil,
        "updated_at" => updated
      })
      |> put_in(["head", "sha"], c.refs["refs/heads/feature"])
      |> put_in(["base", "sha"], c.refs["refs/heads/main"])
      |> put_in(["head", "repo", "node_id"], "R_repo")
      |> put_in(["base", "repo", "node_id"], "R_repo")
      |> put_in(["head", "repo", "full_name"], @full_name)
      |> put_in(["base", "repo", "full_name"], @full_name)

    paired =
      Map.merge(issue, %{
        "id" => 302,
        "number" => 7,
        "node_id" => "I_302",
        "title" => pull["title"],
        "body" => pull["body"],
        "created_at" => pull["created_at"],
        "pull_request" => %{"url" => "https://api.github.com/repos/#{@full_name}/pulls/7"}
      })

    release = %{
      "id" => 501,
      "node_id" => "RE_501",
      "url" => "https://api.github.com/repos/#{@full_name}/releases/501",
      "tag_name" => "v1",
      "name" => "Release #{suffix}",
      "body" => "Release notes",
      "draft" => false,
      "prerelease" => false,
      "target_commitish" => "main",
      "created_at" => "2025-01-02T00:00:00Z",
      "published_at" => "2025-01-03T00:00:00Z",
      "updated_at" => updated,
      "author" => %{"id" => 583_231, "node_id" => "U_583231", "login" => "octocat"},
      "assets" => [%{"id" => 998}]
    }

    %{
      id: @repository_id,
      owner: "octocat",
      name: "Hello-World",
      issues: [paired, issue],
      pulls: [pull],
      releases: [release]
    }
  end

  defp git!(path, args) do
    {value, 0} =
      System.cmd(
        "git",
        ["--git-dir=#{path}", "-c", "user.name=Test", "-c", "user.email=test@example.org" | args],
        stderr_to_stdout: true
      )

    String.trim(value)
  end
end
