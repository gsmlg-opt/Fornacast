defmodule ForgeImports.GitHub.MetadataState do
  @moduledoc "Confirmed inbound projections and unresolved conflicts, separate from bootstrap history."
  use Ecto.Schema

  schema "organization_github_metadata" do
    field :repository_id, :integer
    field :github_repository_id, :integer
    field :kind, Ecto.Enum, values: [:issue, :pull, :release]
    field :github_id, :integer
    field :github_number, :integer
    field :github_issue_id, :integer
    field :local_id, :integer
    field :local_version, :integer
    field :digest, :binary
    field :tag_oid, :string
    field :tag_version, :integer
    field :remote_updated_at, :utc_datetime
    field :conflict, :string
    field :sync_run_id, :integer
    timestamps(type: :utc_datetime)
  end
end
