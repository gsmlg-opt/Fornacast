defmodule ForgeReleases.StorageMaintenance do
  @moduledoc """
  Operator-only, read-only inventory and integrity checks for shared LocalCAS.

  A page walks distinct ready release and LFS digests in lexical order. Resume
  with the returned cursor. For a point-in-time report, run against a restored
  copy with no writers. Live pages can miss keys inserted behind the cursor.
  """
  import Ecto.Query

  alias ForgeReleases.AssetBlob
  alias Fornacast.Repo

  @doc "Logical inventory by state. Shared bytes can appear in both inventories."
  def inventory do
    releases =
      Repo.all(
        from b in AssetBlob,
          group_by: b.state,
          order_by: b.state,
          select: %{state: b.state, objects: count(), bytes: type(sum(b.size), :integer)}
      )

    lfs =
      Repo.one!(
        from l in "lfs_objects",
          select: %{objects: count(), bytes: type(coalesce(sum(l.size), 0), :integer)}
      )

    %{releases: releases, lfs: lfs, capacity: ForgeBlobs.capacity()}
  end

  @doc "Check at most 100 keys. Returns digest-level findings only to the RPC caller."
  def verify_page(cursor \\ nil, limit \\ 25)

  def verify_page(cursor, limit) when is_integer(limit) and limit in 1..100 do
    if is_nil(cursor) or (is_binary(cursor) and Regex.match?(~r/\A[0-9a-f]{64}\z/, cursor)) do
      keys = page_keys(cursor || "", limit + 1)
      {page, more} = Enum.split(keys, limit)

      counts =
        Enum.reduce(page, %{verified: 0, skipped: 0, findings: []}, fn key, acc ->
          case ForgeBlobs.with_digest_lock(key, fn -> check_digest(key) end) do
            :ok -> %{acc | verified: acc.verified + 1}
            :skipped -> %{acc | skipped: acc.skipped + 1}
            {:error, reason} -> %{acc | findings: [{key, reason} | acc.findings]}
            :aborted -> %{acc | findings: [{key, :unavailable} | acc.findings]}
          end
        end)

      {:ok,
       Map.merge(counts, %{
         findings: Enum.reverse(counts.findings),
         next_cursor: if(more == [], do: nil, else: List.last(page))
       })}
    else
      {:error, :invalid_cursor}
    end
  end

  def verify_page(_, _), do: {:error, :invalid_limit}

  # Read a bounded index range per ledger. A shared key counts once per page.
  defp page_keys(after_key, limit) do
    releases =
      Repo.all(
        from b in AssetBlob,
          where: b.state == :ready and b.storage_key > ^after_key,
          order_by: b.storage_key,
          limit: ^limit,
          select: b.storage_key
      )

    lfs =
      Repo.all(
        from l in "lfs_objects",
          where: l.state == "ready" and l.storage_key > ^after_key,
          order_by: l.storage_key,
          limit: ^limit,
          select: l.storage_key
      )

    (releases ++ lfs) |> Enum.uniq() |> Enum.sort()
  end

  defp check_digest(key) do
    release =
      Repo.one(
        from b in AssetBlob, where: b.storage_key == ^key and b.state == :ready, select: b.size
      )

    lfs =
      Repo.one(
        from l in "lfs_objects",
          where: l.storage_key == ^key and l.state == "ready",
          select: l.size
      )

    case [release, lfs] |> Enum.reject(&is_nil/1) |> Enum.uniq() do
      [] ->
        :skipped

      [size] ->
        case ForgeBlobs.stat(key) do
          {:ok, %{size: ^size}} -> ForgeBlobs.verify(key)
          {:ok, _} -> {:error, :size_mismatch}
          {:error, reason} -> {:error, reason}
        end

      _ ->
        {:error, :metadata_mismatch}
    end
  end
end
