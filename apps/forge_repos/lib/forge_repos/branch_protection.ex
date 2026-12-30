defmodule ForgeRepos.BranchProtection do
  @moduledoc """
  Exact protected branch names. A rule requires a pull request even with zero approvals.
  Policy mutations share the same repository writer fence as pushes and merges.
  """
  use Ecto.Schema
  import Ecto.Query
  alias Fornacast.{Audit, Repo}

  schema "branch_protections" do
    field :repository_id, :integer
    field :ref, :string
    field :approvals, :integer
    timestamps(type: :utc_datetime)
  end

  def get(repository, ref), do: Repo.get_by(__MODULE__, repository_id: repository.id, ref: ref)

  def refs(repository) do
    Repo.all(
      from rule in __MODULE__, where: rule.repository_id == ^repository.id, select: rule.ref
    )
    |> MapSet.new()
  end

  def check_direct(repository, refs) do
    if Repo.exists?(
         from rule in __MODULE__,
           where: rule.repository_id == ^repository.id and rule.ref in ^refs
       ),
       do: {:error, :forbidden},
       else: :ok
  end

  def set(actor, repository, branch, count, metadata \\ %{})

  def set(%ForgeAccounts.User{id: uid}, repository, branch, count, metadata)
      when count == :delete or count in 0..6 do
    with {:ok, ref} <- ForgeRepos.GitData.branch_ref(branch),
         {:ok, actor} <- active(uid),
         {:ok, repo} <-
           ForgeRepos.fetch_authorized_repository_by_id(actor, repository.id, :repository_admin) do
      ForgeRepos.with_write_fence(repo, :ref, fn _path, _remaining ->
        Repo.transact(fn ->
          with {:ok, actor} <- active(uid),
               {:ok, current} <-
                 ForgeRepos.fetch_authorized_repository_by_id(actor, repo.id, :repository_admin),
               {:ok, rule} <- change_rule(current, ref, count),
               {:ok, _} <-
                 Audit.record(
                   actor,
                   "branch.protection_changed",
                   "repository",
                   repo.id,
                   %{"ref" => ref, "required_approvals" => if(count != :delete, do: count)},
                   request_metadata: metadata
                 ) do
            {:ok, rule}
          end
        end)
      end)
    end
  end

  def set(_, _, _, _, _),
    do: ForgeRepos.GitData.invalid("BranchProtection", "required_approving_review_count")

  defp active(id) do
    case ForgeAccounts.get_user(id) do
      %{state: :active} = actor -> {:ok, actor}
      _ -> {:error, :forbidden}
    end
  end

  defp change_rule(repository, ref, :delete) do
    case get(repository, ref) do
      nil -> {:ok, nil}
      rule -> Repo.delete(rule)
    end
  end

  defp change_rule(repository, ref, count) do
    rule = get(repository, ref) || %__MODULE__{repository_id: repository.id, ref: ref}
    Repo.insert_or_update(Ecto.Changeset.change(rule, approvals: count))
  end
end
