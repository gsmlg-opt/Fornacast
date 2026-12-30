defmodule ForgeImports.GitHub.MetadataSync do
  @moduledoc """
  Inbound metadata following a verified Git/LFS synchronization. Reads the complete
  provider inventory, applies changed objects independently, and never infers a
  deletion from absence. No credential or provider payload is stored in Styx.
  """
  import Ecto.Query
  alias ForgeGitHub.{Client, ReleaseClient, ReleaseSyncProjection}
  alias ForgeImports.GitHub.{MetadataApply, MetadataMapper, MetadataState}
  alias Fornacast.Repo

  def run(context, token, opts) do
    with :ok <- context.authorize.(),
         {:ok, issues} <- Client.repository_issues(token, context.owner, context.name, opts),
         :ok <- context.verify.(),
         :ok <- each(Enum.sort_by(issues, & &1["number"]), &issue(context, token, opts, &1)),
         :ok <- releases(context, token, opts, nil),
         :ok <- context.authorize.() do
      if Repo.exists?(
           from m in MetadataState,
             where:
               m.sync_run_id == ^context.run_id and m.repository_id == ^context.repository.id and
                 not is_nil(m.conflict)
         ),
         do: {:error, :metadata_conflict},
         else: :ok
    end
  end

  defp issue(context, token, opts, row) do
    case MetadataMapper.issue(row) do
      {:ok, %{inserted_at: %DateTime{}, updated_at: %DateTime{}} = issue} ->
        fields = %{
          "title" => issue.title,
          "body" => if(issue.body == "", do: nil, else: issue.body),
          "state" => to_string(issue.state),
          "state_reason" => issue.state_reason && to_string(issue.state_reason)
        }

        MetadataApply.reconcile(context, Map.merge(issue, %{fields: fields, kind: :issue}))

      {:ok, _} ->
        {:error, :invalid_issue}

      {:skip, :pull_request_issue, candidate} ->
        pull(context, token, opts, candidate, row)

      {:error, _} = error ->
        error
    end
  end

  defp pull(c, token, opts, candidate, issue) do
    with :ok <- c.authorize.(),
         {:ok, payload} <- Client.pull_request(token, c.owner, c.name, candidate.number, opts),
         :ok <- c.authorize.(),
         {:ok, remote} <- pull_id(c, payload, candidate) do
      case MetadataMapper.pull_observation(payload, issue, c.github_repository_id,
             expected_issue_id: candidate.github_issue_id,
             source_full_name: "#{c.owner}/#{c.name}",
             staged_refs: c.refs
           ) do
        {:ok, %{inserted_at: %DateTime{}} = mapped} ->
          remote =
            Map.merge(mapped, %{
              kind: :pull,
              fields: mapped.snapshot,
              merge_state: Map.take(mapped, [:merged_at, :merge_commit_sha])
            })

          MetadataApply.reconcile(c, remote)

        {:skip, reason, _} ->
          unconfirmed_pull(c, remote, issue, reason)

        {:error, :invalid_pull} ->
          if is_nil(get_in(payload, ["head", "repo"])),
            do: unconfirmed_pull(c, remote, issue, :deleted_branch),
            else: {:error, :invalid_pull}

        {:ok, _} ->
          {:error, :invalid_pull}

        {:error, _} = error ->
          error
      end
    end
  end

  defp pull_id(c, payload, candidate) do
    with {:ok, id} <- ForgeGitHub.User.id(payload["id"]),
         true <- payload["number"] == candidate.number,
         true <- get_in(payload, ["base", "repo", "id"]) == c.github_repository_id do
      {:ok, Map.merge(candidate, %{kind: :pull, github_id: id})}
    else
      _ -> {:error, :pull_issue_identity_mismatch}
    end
  end

  # Closed historical pulls often outlive their refs. Never hide a lost ref
  # when the pull was already bound locally.
  defp unconfirmed_pull(c, remote, issue, reason) do
    if issue["state"] == "closed" and not tracked_pull?(c, remote),
      do: :ok,
      else: MetadataApply.conflict(c, remote, reason)
  end

  defp tracked_pull?(c, remote) do
    Repo.exists?(
      from s in MetadataState,
        where:
          s.repository_id == ^c.repository.id and
            s.github_repository_id == ^c.github_repository_id and
            s.kind == :pull and s.github_id == ^remote.github_id
    ) or
      Repo.exists?(
        from m in ForgeImports.ObjectMapping,
          where:
            m.hidden_repository_id == ^c.repository.id and
              m.github_repository_id == ^c.github_repository_id and
              m.object_kind == "pull_request" and m.github_object_id == ^remote.github_id
      )
  end

  defp releases(c, token, opts, cursor) do
    with :ok <- c.authorize.(),
         {:ok, page} <- ReleaseClient.list_releases_page(token, c.owner, c.name, cursor, opts),
         :ok <- c.verify.(),
         :ok <- each(page.releases, &release(c, &1)) do
      if page.next_cursor, do: releases(c, token, opts, page.next_cursor), else: :ok
    end
  end

  defp release(c, row) do
    with {:ok, release} <- ReleaseSyncProjection.from_remote(row) do
      MetadataApply.reconcile(c, %{
        kind: :release,
        github_id: release.github_object_id,
        fields: release.snapshot,
        immutable: release.immutable,
        inserted_at: release.remote_created_at,
        updated_at: release.remote_updated_at,
        author_github_user_id: release.raw_author["id"],
        author_login: release.raw_author["login"]
      })
    end
  end

  defp each(rows, fun) do
    Enum.reduce_while(rows, :ok, fn row, :ok ->
      case fun.(row) do
        :ok -> {:cont, :ok}
        {:error, _} = error -> {:halt, error}
      end
    end)
  end
end
