defmodule ForgeImports.GitHub.MetadataApply do
  @moduledoc false
  import Ecto.Query
  alias Ecto.Multi
  alias ForgeAccounts.GitHubIdentity
  alias ForgeImports.GitHub.MetadataState
  alias ForgeImports.ObjectMapping
  alias Fornacast.Repo

  @conflicts [
    :local_change,
    :local_deleted,
    :identity_changed,
    :merge_state_changed,
    :immutable_release,
    :namespace_collision,
    :tag_conflict,
    :tag_unconfirmed,
    :unsupported_merge_state,
    :immutable_identity,
    :stale_local_version,
    :stale_local_snapshot,
    :stale_remote_observation,
    :source_drift,
    :stale_local_relationships,
    :invalid_projection
  ]

  def reconcile(c, remote) do
    result =
      with :ok <- c.authorize.() do
        with_refs(c, remote, fn proof ->
          Repo.transact(fn ->
            with :ok <- c.authorize.(),
                 stored <- load(c, remote),
                 {:ok, state} <- state(stored, remote),
                 :ok <- confirm_mirror(c, remote),
                 proof <- tag_version(proof, state),
                 {:ok, local} <- projection(state),
                 {:ok, confirmed} <- decide(c, remote, state, local, proof),
                 :ok <- c.authorize.() do
              save(stored, %{
                github_issue_id: remote[:github_issue_id],
                tag_oid: proof && proof.confirmed_oid,
                tag_version: proof && proof.ref_state_lock_version,
                sync_run_id: c.run_id,
                local_id: confirmed.local_resource_id,
                local_version: confirmed.local_version,
                remote_updated_at: remote.updated_at,
                digest: digest(confirmed),
                conflict: nil
              })
            end
          end)
        end)
      end

    case result do
      {:ok, _} -> :ok
      {:error, reason} when reason in @conflicts -> conflict(c, remote, reason)
      {:error, _} = error -> error
    end
  end

  def conflict(c, remote, reason) do
    Repo.transact(fn ->
      with :ok <- c.authorize.() do
        current = load(c, remote)
        save(current, %{sync_run_id: c.run_id, conflict: Atom.to_string(reason)})
      end
    end)
    |> case do
      {:ok, _} -> :ok
      {:error, _} = error -> error
    end
  end

  # Serialize first-time identity allocation with repository lifecycle changes.
  # Existing rows are also locked by each domain projection below.
  defp load(c, remote) do
    Repo.one(
      from r in ForgeRepos.Repository,
        where:
          r.id == ^c.repository.id and r.generation == ^c.repository.generation and
            r.owner_user_id == ^c.repository.owner_user_id and r.lifecycle == :ready and
            is_nil(r.deleted_at),
        lock: "FOR UPDATE"
    ) || Repo.rollback(:stale_repository)

    Repo.one(
      from s in MetadataState,
        where:
          s.repository_id == ^c.repository.id and
            s.github_repository_id == ^c.github_repository_id and
            s.kind == ^remote.kind and s.github_id == ^remote.github_id,
        lock: "FOR UPDATE"
    ) ||
      %MetadataState{
        repository_id: c.repository.id,
        github_repository_id: c.github_repository_id,
        kind: remote.kind,
        github_id: remote.github_id,
        github_number: remote[:number],
        github_issue_id: remote[:github_issue_id]
      }
  end

  defp save(state, attrs) do
    state
    |> Ecto.Changeset.change(attrs)
    |> Ecto.Changeset.unique_constraint(:local_id, name: :organization_github_metadata_target)
    |> Repo.insert_or_update()
    |> case do
      {:ok, saved} -> {:ok, saved}
      {:error, _} -> {:error, :identity_changed}
    end
  end

  defp state(state, remote) do
    cond do
      state.github_number && state.github_number != remote[:number] ->
        {:error, :identity_changed}

      state.github_issue_id && state.github_issue_id != remote[:github_issue_id] ->
        {:error, :identity_changed}

      state.local_id ->
        {:ok, state}

      true ->
        seed(state, remote)
    end
  end

  # Read bootstrap provenance once. Keep historical import rows immutable.
  defp seed(state, remote) do
    kind = if remote.kind == :pull, do: "pull_request", else: to_string(remote.kind)

    mapping =
      Repo.get_by(ObjectMapping,
        hidden_repository_id: state.repository_id,
        github_repository_id: state.github_repository_id,
        object_kind: kind,
        github_object_id: remote.github_id
      )

    if mapping do
      evidence = mapping.source_evidence || %{}

      if remote.kind == :pull and evidence["github_issue_object_id"] != remote.github_issue_id do
        {:error, :identity_changed}
      else
        {:ok,
         %{
           state
           | local_id: mapping.local_resource_id,
             local_version: evidence["imported_local_version"] || 1,
             remote_updated_at: timestamp(evidence["remote_updated_at"])
         }}
      end
    else
      {:ok, state}
    end
  end

  defp timestamp(nil), do: nil

  defp timestamp(value) do
    case DateTime.from_iso8601(value) do
      {:ok, date, _} -> date
      _ -> nil
    end
  end

  defp projection(%{local_id: nil}), do: {:ok, nil}

  defp projection(state) do
    result =
      case state.kind do
        :issue -> ForgeIssues.sync_projection(state.repository_id, :issue, state.local_id)
        :pull -> ForgePulls.sync_projection(state.repository_id, :pull, state.local_id)
        :release -> ForgeReleases.release_sync_projection(state.repository_id, state.local_id)
      end

    case result do
      {:ok, %{deleted: true}} -> {:error, :local_deleted}
      {:error, :not_found} -> {:error, :local_deleted}
      other -> other
    end
  end

  defp decide(c, remote, state, local, proof) do
    cond do
      state.remote_updated_at &&
          DateTime.compare(remote.updated_at, state.remote_updated_at) == :lt ->
        {:error, :stale_remote_observation}

      local && remote.kind == :pull && remote.merge_state != local.merge_state ->
        {:error, :merge_state_changed}

      local && remote.kind == :pull && local.head_repository_id != head_repository(c, remote) ->
        {:error, :identity_changed}

      local && digest(local) == digest(remote) ->
        {:ok, local}

      local &&
          (local.local_version != state.local_version or
             (not is_nil(state.digest) and state.digest != digest(local))) ->
        {:error, :local_change}

      remote.kind == :release and
          (remote.immutable or
             (not is_nil(local) and
                Repo.get!(ForgeReleases.Release, local.local_resource_id).immutable)) ->
        {:error, :immutable_release}

      true ->
        write(c, remote, local, proof)
    end
  end

  defp digest(value) do
    canonical = {value.fields, Map.get(value, :merge_state)}
    :crypto.hash(:sha256, :erlang.term_to_binary(canonical, [:deterministic]))
  end

  defp write(c, remote, local, proof) do
    with {:ok, author} <- author(remote, local) do
      request = %{
        action: if(local, do: :update, else: :create),
        repository_id: c.repository.id,
        local_resource_id: local && local.local_resource_id,
        expected_local_version: if(local, do: local.local_version, else: :missing),
        fields: remote.fields,
        provenance: %{origin: :github, correlation_id: "organization-sync-#{c.run_id}"}
      }

      request =
        if local do
          Map.put(request, :expected_fields, local.fields)
        else
          Map.merge(request, %{
            author_github_identity_id: author.id,
            inserted_at: remote.inserted_at,
            updated_at: remote.updated_at
          })
        end

      case Repo.transaction(domain(c, request, remote, local, proof)) do
        {:ok, %{applied: projection}} ->
          if digest(projection) == digest(remote),
            do: {:ok, projection},
            else: {:error, :invalid_projection}

        {:error, _, %Ecto.Changeset{}, _} ->
          {:error, :invalid_projection}

        {:error, _, reason, _} ->
          {:error, reason}
      end
    end
  end

  defp domain(_, request, %{kind: :issue} = remote, local, _) do
    ForgeIssues.append_sync_apply(
      Multi.new(),
      :applied,
      Map.merge(request, %{
        resource_kind: :issue,
        github_number: remote.number,
        local_label_ids: if(local, do: local.label_ids, else: []),
        assignee_refs: if(local, do: local.assignee_refs, else: [])
      })
    )
  end

  defp domain(c, request, %{kind: :pull} = remote, nil, _) do
    attrs =
      request
      |> Map.drop([:action, :local_resource_id, :expected_local_version])
      |> Map.merge(%{
        resource_kind: :pull,
        head_repository_id: head_repository(c, remote),
        merge_state: remote.merge_state,
        local_label_ids: [],
        assignee_refs: []
      })

    ForgePulls.append_sync_create(Multi.new(), :applied, attrs)
  end

  defp domain(_, request, %{kind: :pull}, local, _) do
    ForgePulls.append_sync_apply(
      Multi.new(),
      :applied,
      Map.merge(request, %{resource_kind: :pull, expected_merge_state: local.merge_state})
    )
  end

  defp domain(_, request, %{kind: :release} = remote, local, proof) do
    attrs = Map.merge(request, %{tag_proof: proof, updated_at: remote.updated_at})

    attrs =
      if local,
        do: Map.put(attrs, :expected_deleted, false),
        else: Map.put(attrs, :expected_fields, %{})

    ForgeReleases.append_sync_release_apply(Multi.new(), :applied, attrs)
  end

  defp head_repository(c, remote) do
    if c.github_repository_id == remote.head_github_repository_id, do: c.repository.id
  end

  defp author(_, local) when not is_nil(local), do: {:ok, nil}
  defp author(%{author_deleted: true}, _), do: {:ok, ForgeAccounts.github_deleted_identity()}

  defp author(%{author_github_user_id: id} = remote, _) do
    case Repo.get_by(GitHubIdentity, github_user_id: id) do
      %GitHubIdentity{} = identity ->
        {:ok, identity}

      nil ->
        ForgeAccounts.observe_github_identity(
          %{
            github_user_id: id,
            login: Map.get(remote, :author_login, "gh-#{id}"),
            avatar_url: nil,
            profile_url: nil
          },
          DateTime.utc_now(:second)
        )
    end
  end

  # A legacy writer has no MirrorRefState. Version its confirmed tag observations
  # under the metadata row lock. The writer fence covers the read and commit.
  defp tag_version(%{ref_state_lock_version: nil} = proof, state) do
    version =
      if state.tag_oid == proof.confirmed_oid,
        do: state.tag_version,
        else: (state.tag_version || 0) + 1

    %{proof | ref_state_lock_version: version}
  end

  defp tag_version(proof, _), do: proof

  defp confirm_mirror(%{mirror_id: nil}, _), do: :ok
  defp confirm_mirror(_, %{kind: :issue}), do: :ok

  defp confirm_mirror(c, remote) do
    refs =
      case remote.kind do
        :pull -> pull_refs(c, remote)
        :release -> ["refs/tags/" <> remote.fields["tag_name"]]
      end

    rows =
      Repo.all(
        from r in ForgeMirrors.MirrorRefState,
          where:
            r.repository_mirror_id == ^c.mirror_id and r.ref_name in ^refs and
              r.state == :confirmed and r.confirmed_oid == r.last_local_oid and
              r.confirmed_oid == r.last_remote_oid,
          lock: "FOR SHARE"
      )

    if length(rows) == length(refs) and
         Enum.all?(rows, fn row ->
           row.lock_version == c.versions[row.ref_name] and
             row.confirmed_oid == c.refs[row.ref_name]
         end), do: :ok, else: {:error, :source_drift}
  end

  defp pull_refs(c, remote) do
    if head_repository(c, remote),
      do: Enum.uniq([remote.head_ref, remote.base_ref]),
      else: [remote.base_ref]
  end

  defp with_refs(_, %{kind: :issue}, fun), do: fun.(nil)

  defp with_refs(c, %{kind: :pull} = remote, fun) do
    refs = pull_refs(c, remote)

    ForgeRepos.with_write_fence(c.repository, :ref, fn path, remaining ->
      if Enum.all?(refs, fn ref ->
           GitCore.exact_ref(path, ref, deadline_ms: remaining) == {:ok, Map.fetch!(c.refs, ref)}
         end), do: fun.(nil), else: {:error, :source_drift}
    end)
  end

  defp with_refs(c, %{kind: :release, fields: %{"tag_name" => tag}}, fun) do
    ref = "refs/tags/" <> tag

    ForgeRepos.with_write_fence(c.repository, :ref, fn path, remaining ->
      with oid when is_binary(oid) <- c.refs[ref],
           {:ok, ^oid} <- GitCore.exact_ref(path, ref, deadline_ms: remaining) do
        fun.(%{
          repository_id: c.repository.id,
          tag_name: tag,
          ref_name: ref,
          confirmed_oid: oid,
          local_oid: oid,
          remote_oid: oid,
          confirmed_at: DateTime.utc_now(:second),
          ref_state_lock_version: c.versions[ref]
        })
      else
        _ -> {:error, :tag_unconfirmed}
      end
    end)
  end
end
