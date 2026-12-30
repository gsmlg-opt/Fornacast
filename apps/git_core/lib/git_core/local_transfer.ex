defmodule GitCore.LocalTransfer do
  @moduledoc """
  Local transfers between managed bare repositories. Git negotiates reachable
  objects through upload-pack, never copying another repository's config,
  alternates or hard links. Only branch and tag refs are eligible for copying.
  """
  alias GitCore.Remote.Process, as: Child

  def fork(source, target, only_branch, deadline) do
    refs =
      case only_branch do
        nil -> ["refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"]
        branch -> ["refs/heads/#{branch}:refs/heads/#{branch}"]
      end

    transfer(source, target, refs, deadline)
  end

  defp transfer(source, target, refs, deadline) do
    with true <-
           Path.type(source) == :absolute and Path.type(target) == :absolute and source != target,
         true <- System.monotonic_time(:millisecond) < deadline,
         git when is_binary(git) <- System.find_executable("git"),
         :ok <-
           GitCore.RemoteLimiter.with_permit(fn -> run(git, source, target, refs, deadline) end) do
      :ok
    else
      _ -> {:error, {:unavailable, :local_transfer}}
    end
  end

  defp run(git, source, target, refs, deadline) do
    owner = self()

    task =
      Task.async(fn ->
        Process.flag(:trap_exit, true)
        monitor = Process.monitor(owner)

        argv = [
          git,
          "--git-dir=" <> target,
          "-c",
          "core.hooksPath=/dev/null",
          "-c",
          "fetch.fsckObjects=true",
          "-c",
          "fetch.writeCommitGraph=false",
          "fetch",
          "--quiet",
          "--no-write-fetch-head",
          "--no-auto-maintenance",
          "--no-tags",
          "--no-recurse-submodules",
          "--",
          source | refs
        ]

        opts = [
          group: :new,
          kill_wait_ms: GitCore.Limits.get(:remote_cleanup_wait_ms),
          kill_escalation_ms: GitCore.Limits.get(:remote_kill_escalation_ms),
          env: [
            {"PATH", Path.dirname(git)},
            {"HOME", "/nonexistent"},
            {"GIT_CONFIG_NOSYSTEM", "1"},
            {"GIT_CONFIG_GLOBAL", "/dev/null"},
            {"GIT_TERMINAL_PROMPT", "0"},
            {"GIT_ALLOW_PROTOCOL", "file"},
            {"GIT_PROTOCOL_FROM_USER", "0"}
          ]
        ]

        with {:ok, handle} <- Child.start(argv, opts),
             {:ok, _} <-
               Child.await(handle,
                 output_limit: GitCore.Limits.get(:remote_output_bytes),
                 poll_interval: GitCore.Limits.get(:remote_poll_interval_ms),
                 absolute_deadline: deadline,
                 cancel?: fn -> false end,
                 heartbeat: fn -> :ok end,
                 parent_monitor: monitor,
                 owner_exit_pid: owner
               ) do
          :ok
        end
      end)

    Task.await(task, :infinity)
  end
end
