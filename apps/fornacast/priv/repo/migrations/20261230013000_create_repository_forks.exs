defmodule Fornacast.Repo.Migrations.CreateRepositoryForks do
  use Ecto.Migration

  def change do
    create table(:repository_forks, primary_key: false) do
      add(:repository_id, references(:repositories, on_delete: :delete_all), primary_key: true)
      add(:parent_id, references(:repositories, on_delete: :delete_all), null: false)
      add(:source_id, references(:repositories, on_delete: :delete_all), null: false)
      timestamps(type: :utc_datetime)
    end

    create(index(:repository_forks, [:parent_id]))
    create(index(:repository_forks, [:source_id]))

    if repo().__adapter__() == Ecto.Adapters.Postgres do
      create(
        constraint(:repository_forks, :distinct_fork,
          check: "repository_id <> parent_id AND repository_id <> source_id"
        )
      )
    end
  end
end
