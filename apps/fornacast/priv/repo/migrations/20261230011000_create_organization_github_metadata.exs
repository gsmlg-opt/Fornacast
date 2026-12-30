defmodule Fornacast.Repo.Migrations.CreateOrganizationGitHubMetadata do
  use Ecto.Migration

  def change do
    create table(:organization_github_metadata) do
      add(:repository_id, references(:repositories, on_delete: :delete_all), null: false)
      add(:github_repository_id, :bigint, null: false)
      add(:kind, :string, null: false)
      add(:github_id, :bigint, null: false)
      add(:github_number, :bigint)
      add(:github_issue_id, :bigint)
      add(:local_id, :bigint)
      add(:local_version, :bigint)
      add(:digest, :binary)
      add(:tag_oid, :string)
      add(:tag_version, :bigint)
      add(:remote_updated_at, :utc_datetime)
      add(:conflict, :string)
      add(:sync_run_id, references(:organization_pat_sync_runs, on_delete: :nilify_all))
      timestamps(type: :utc_datetime)
    end

    create(
      unique_index(
        :organization_github_metadata,
        [:repository_id, :github_repository_id, :kind, :github_id],
        name: :organization_github_metadata_source
      )
    )

    create(
      unique_index(:organization_github_metadata, [:repository_id, :kind, :local_id],
        name: :organization_github_metadata_target
      )
    )

    create(
      index(:organization_github_metadata, [:sync_run_id, :repository_id],
        where: "conflict IS NOT NULL",
        name: :organization_github_metadata_conflicts
      )
    )
  end
end
