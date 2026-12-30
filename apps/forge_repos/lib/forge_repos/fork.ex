defmodule ForgeRepos.Fork do
  @moduledoc "Direct ancestry and the original repository identity of a local Git fork."
  use Ecto.Schema
  import Ecto.Query

  alias Fornacast.Repo
  alias ForgeRepos.Repository

  @primary_key {:repository_id, :integer, autogenerate: false}
  schema "repository_forks" do
    field :parent_id, :integer
    field :source_id, :integer
    timestamps(type: :utc_datetime)
  end

  def source_id(repo_id) do
    Repo.one(
      from edge in __MODULE__, where: edge.repository_id == ^repo_id, select: edge.source_id
    ) || repo_id
  end

  def linked?(repo_id, head_id) when is_integer(head_id) and repo_id != head_id do
    source_id(repo_id) == source_id(head_id)
  end

  def linked?(_, _), do: false

  def public_head(repository, head_id, actor, permission) do
    with :public <- repository.visibility,
         true <- linked?(repository.id, head_id),
         {:ok, %Repository{visibility: :public} = head} <-
           ForgeRepos.fetch_authorized_repository_by_id(actor, head_id, permission) do
      {:ok, head}
    else
      _ -> {:error, :cross_repository_head}
    end
  end

  @doc "Loads visible source names together for one page of local pull requests."
  def public_names(%Repository{visibility: :public, id: id}, head_ids) do
    case head_ids |> Enum.reject(&(&1 == id or is_nil(&1))) |> Enum.uniq() do
      [] ->
        %{}

      ids ->
        root = source_id(id)

        Repo.all(
          from head in Repository,
            join: owner in ForgeAccounts.User,
            on: owner.id == head.owner_user_id,
            left_join: edge in __MODULE__,
            on: edge.repository_id == head.id,
            where:
              head.id in ^ids and head.visibility == :public and head.lifecycle == :ready and
                is_nil(head.deleted_at) and owner.state == :active and
                coalesce(edge.source_id, head.id) == ^root,
            select: {head.id, owner.username, head.slug}
        )
        |> Map.new(fn {id, owner, name} -> {id, "#{owner}/#{name}"} end)
    end
  end

  def public_names(_, _), do: %{}

  def insert(repo, parent, child, only_default) do
    with {:ok, edge} <-
           repo.insert(%__MODULE__{
             repository_id: child.id,
             parent_id: parent.id,
             source_id: source_id(parent.id)
           }) do
      # The Git history is independent. LFS payloads are immutable CAS objects
      # and only already-published associations are eligible for sharing.
      if not only_default do
        now = DateTime.utc_now(:second)

        associations =
          from object in "lfs_repository_objects",
            where: object.repository_id == ^parent.id and object.reachable,
            select: %{
              repository_id: type(^child.id, :integer),
              oid_sha256: object.oid_sha256,
              first_seen_ref: object.first_seen_ref,
              reachable: true,
              inserted_at: type(^now, :utc_datetime),
              updated_at: type(^now, :utc_datetime)
            }

        repo.insert_all("lfs_repository_objects", associations)
      end

      {:ok, edge}
    end
  end
end
