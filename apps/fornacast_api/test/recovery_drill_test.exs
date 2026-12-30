defmodule FornacastAPI.RecoveryDrillTest do
  use ExUnit.Case, async: true

  @scripts Path.expand("../../../scripts", __DIR__)

  test "Compose drill refuses a different project, database or run before invoking Docker" do
    env = %{
      "GITHUB_ACTIONS" => "true",
      "GITHUB_RUN_ID" => "123",
      "GITHUB_RUN_ATTEMPT" => "4",
      "COMPOSE_PROJECT_NAME" => "fornacast-e2e-123-4",
      "POSTGRES_DB" => "fornacast_compose_e2e"
    }

    for {key, value} <- [
          {"GITHUB_ACTIONS", "false"},
          {"GITHUB_RUN_ID", "invalid"},
          {"GITHUB_RUN_ATTEMPT", "3"},
          {"COMPOSE_PROJECT_NAME", "production"},
          {"POSTGRES_DB", "production"}
        ] do
      assert {message, 64} =
               System.cmd(Path.join(@scripts, "compose_recovery_drill.sh"), [],
                 env: Map.to_list(Map.put(env, key, value)),
                 stderr_to_stdout: true
               )

      assert message =~ "isolated E2E project"
    end
  end

  test "local drill requires an explicit local database endpoint" do
    for host <- [nil, "remote.example", "/tmp,remote.example"] do
      assert {message, 64} =
               System.cmd(Path.join(@scripts, "local_recovery_drill.sh"), [],
                 env: [{"PGHOST", host}],
                 stderr_to_stdout: true
               )

      assert message =~ "set PGHOST"
    end
  end
end
