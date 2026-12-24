defmodule Fornacast.Repo.MigrationTest do
  use ExUnit.Case, async: false

  alias Ecto.Adapters.SQL

  defmodule MigrationRepo do
    use Ecto.Repo, otp_app: :fornacast, adapter: Ecto.Adapters.Turso
  end

  @migrations Path.expand("../priv/repo/migrations", __DIR__)

  @tag :tmp_dir
  test "historical Turso checks reject invalid writes on both new and added columns", %{
    tmp_dir: tmp_dir
  } do
    start_supervised!({MigrationRepo, database: Path.join(tmp_dir, "checks.db"), pool_size: 1})

    Ecto.Migrator.run(MigrationRepo, @migrations, :up, to: 20_260_703_000_100, log: false)

    SQL.query!(MigrationRepo, """
    INSERT INTO users (id, username, email, password_hash, inserted_at, updated_at)
    VALUES (1, 'alice', 'alice@example.test', 'unused', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
    """)

    assert {:error, error} = SQL.query(MigrationRepo, "UPDATE users SET role = 'invalid'")
    assert Exception.message(error) =~ "users_role_check"

    SQL.query!(MigrationRepo, """
    INSERT INTO repositories (owner_user_id, slug, name, storage_path, inserted_at, updated_at)
    VALUES (1, 'demo', 'Demo', 'demo.git', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
    """)

    Ecto.Migrator.run(MigrationRepo, @migrations, :up, to: 20_260_825_000_430, log: false)

    assert %{rows: [["ready", 1, 0]]} =
             SQL.query!(
               MigrationRepo,
               "SELECT lifecycle, generation, write_version FROM repositories"
             )

    assert {:error, error} = SQL.query(MigrationRepo, "UPDATE repositories SET generation = 0")
    assert Exception.message(error) =~ "repositories_generation_positive_check"

    assert {:error, error} =
             SQL.query(MigrationRepo, """
             INSERT INTO github_identities (kind, login, inserted_at, updated_at)
             VALUES ('invalid', 'alice', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)
             """)

    assert Exception.message(error) =~ "github_identities_kind_check"
  end
end
