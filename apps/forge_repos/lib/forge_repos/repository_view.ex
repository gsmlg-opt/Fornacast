defmodule ForgeRepos.RepositoryView do
  alias ForgeAccounts.{Organization, User}
  alias ForgeRepos.Repository

  @enforce_keys [:repository, :owner, :permissions, :size_kib]
  defstruct [:repository, :owner, :permissions, :size_kib, :fork, forks_count: 0]

  @type t :: %__MODULE__{
          repository: Repository.t(),
          owner: User.t() | Organization.t(),
          permissions: %{admin: boolean(), push: boolean(), pull: boolean()},
          size_kib: non_neg_integer(),
          fork: struct() | nil,
          forks_count: non_neg_integer()
        }
end
