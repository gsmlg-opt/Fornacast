defmodule ForgePulls.ForkHead do
  @moduledoc """
  Resolves a submitted public fork branch to a server-owned repository ID.
  Revalidates the network before a branch read. Only the selected commit and
  its ancestors are transferred. The base repository never follows a URL or
  publishes the contributor's branch.
  """

  alias ForgeRepos.{Fork, Repository}

  def resolve(repository, actor, owner, name, permission) do
    with {:ok, head} <- ForgeRepos.fetch_authorized_repository(actor, owner, name, permission),
         {:ok, _} <- Fork.public_head(repository, head.id, actor, permission) do
      {:ok, head.id}
    else
      _ -> {:error, :cross_repository_head}
    end
  end

  def reauthorize(%Repository{id: id}, id, _actor), do: :ok

  def reauthorize(repository, id, actor) do
    with {:ok, _} <- Fork.public_head(repository, id, actor, :repository_write), do: :ok
  end

  def available?(%Repository{id: id}, id), do: true

  def available?(repository, id),
    do: match?({:ok, _}, Fork.public_head(repository, id, nil, :repository_read))

  def snapshot(repository, head_id, ref, target_path, deadline, mode \\ :read) do
    with {:ok, head} <- Fork.public_head(repository, head_id, nil, :repository_read) do
      ForgeRepos.with_repository_read(head, deadline, fn handle ->
        source_path = ForgeRepos.repository_read_path(handle)

        with {:ok, oid} when is_binary(oid) <- exact(source_path, ref, deadline),
             {:ok, ^oid} <-
               import_commit(repository, source_path, target_path, oid, deadline, mode),
             {:ok, ^oid} <- exact(source_path, ref, deadline) do
          {:ok, %{ref: ref, oid: oid}}
        else
          {:ok, nil} -> {:error, :invalid_head}
          {:ok, _} -> {:error, :head_changed}
          {:error, %GitCore.Error{kind: kind}} -> {:error, {:unavailable, kind}}
          {:error, _} = error -> error
        end
      end)
    end
  end

  defp exact(path, ref, deadline) do
    remaining = deadline - System.monotonic_time(:millisecond)

    if remaining > 0,
      do: GitCore.exact_ref(path, ref, deadline_ms: remaining),
      else: {:error, {:unavailable, :scan_timeout}}
  end

  # During merge we already hold the base writer. For comparison and PR creation
  # acquire it only when new objects must be materialized. A read handle pins
  # the source generation while the native copy verifies the object closure.
  defp import_commit(_repository, source, target, oid, deadline, :locked) do
    remaining = deadline - System.monotonic_time(:millisecond)

    if remaining > 0,
      do: GitCore.materialize_merge_head(source, target, oid, deadline_ms: remaining),
      else: {:error, {:unavailable, :write_timeout}}
  end

  defp import_commit(repository, source, target, oid, deadline, :read) do
    case GitCore.commit(target, oid) do
      {:ok, _} ->
        {:ok, oid}

      _ ->
        ForgeRepos.with_write_fence(repository, :merge, fn path, remaining ->
          if path == target do
            limit = min(deadline, System.monotonic_time(:millisecond) + remaining)
            import_commit(repository, source, target, oid, limit, :locked)
          else
            {:error, {:unavailable, :stale_repository}}
          end
        end)
    end
  end
end
