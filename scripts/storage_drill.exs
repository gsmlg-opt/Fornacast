defmodule Fornacast.StorageDrill do
  @moduledoc false
  @name "recovery-drill"
  @tag "drill-v1"
  @lfs_bytes "Fornacast recovery drill LFS payload\n"
  @asset_bytes "Fornacast recovery drill release asset\n"

  # The local drill starts a fresh VM for each phase and uses two fresh databases.
  # All storage paths must be overridden before Concord or the CAS starts.
  def local(phase) when phase in ["write", "verify"] do
    db = System.fetch_env!("POSTGRES_TEST_DB")
    true = Regex.match?(~r/\Afornacast_drill_[a-f0-9]{16}(_restored)?\z/, db)
    true = System.fetch_env!("MIX_ENV") == "test"
    data = System.fetch_env!("FORNACAST_DRILL_DATA")
    root = Path.join(data, "release-assets")
    config = Application.fetch_env!(:fornacast, Fornacast.Repo)
    ^db = Keyword.fetch!(config, :database)

    Application.put_env(
      :fornacast,
      Fornacast.Repo,
      Keyword.put(config, :pool, DBConnection.ConnectionPool)
    )

    Application.put_env(:fornacast, :auto_migrate, false)
    Application.put_env(:fornacast, :repo_storage_root, Path.join(data, "repos"))
    Application.put_env(:fornacast, :blob_storage_root, root)
    Application.put_env(:fornacast, :release_asset_storage_root, root)
    Application.put_env(:concord, :data_dir, Path.join(root, "concord"))

    Application.put_env(:concord, :turso,
      enabled: true,
      database: Path.join(data, "config.db"),
      pool_size: 1
    )

    for {key, path} <- [
          data_root: root,
          blob_root: Path.join(root, "cas"),
          tmp_root: Path.join(root, "tmp"),
          ra_root: Path.join(root, "ra"),
          metadata_root: Path.join(root, "concord")
        ] do
      Application.put_env(:ex_storage_service, key, path)
    end

    {:ok, _} = Application.ensure_all_started(:forge_releases)
    {:ok, _} = Application.ensure_all_started(:git_lfs)

    case phase do
      "write" ->
        {:ok, admin} =
          ForgeAccounts.create_first_admin(%{
            username: "compose",
            email: "compose@example.test",
            password: Base.encode64(:crypto.strong_rand_bytes(24))
          })

        Fornacast.Setup.mark_initialized!(admin)
        seed()

      "verify" ->
        verify()
    end
  end

  def seed do
    actor = drill_owner!()
    :ok = Fornacast.ConfigStore.put("storage-drill", "snapshot-v1")

    {:ok, repo} =
      ForgeRepos.create_repository(actor, %{name: @name, slug: @name, default_branch: "main"})

    write_refs!(ForgeRepos.absolute_storage_path(repo))
    {:ok, reservation} = GitLFS.reserve_upload(repo, digest(@lfs_bytes), byte_size(@lfs_bytes))
    {:ok, staged, :done} = GitLFS.stage_upload(reservation, reader(@lfs_bytes), :start)
    {:ok, _} = GitLFS.commit_upload(staged)

    {:ok, release} =
      ForgeReleases.create(actor, actor.username, @name, %{"tag_name" => @tag}, %{})

    attrs = %{"name" => "release.bin", "content_type" => "application/octet-stream"}

    {:ok, _, :done} =
      ForgeReleases.upload_asset(
        actor,
        actor.username,
        @name,
        release.id,
        attrs,
        reader(@asset_bytes),
        :start
      )

    verify()
  end

  def verify do
    actor = drill_owner!()
    true = Fornacast.Setup.initialized?()
    {:ok, "snapshot-v1"} = Fornacast.ConfigStore.fetch("storage-drill")

    {:ok, repo} =
      ForgeRepos.fetch_authorized_repository(actor, actor.username, @name, :repository_read)

    path = ForgeRepos.absolute_storage_path(repo)
    git!(path, ["fsck", "--full"])
    oid = git!(path, ["rev-parse", "refs/heads/main"])
    ^oid = git!(path, ["rev-parse", "refs/tags/" <> @tag])
    true = git!(path, ["show", "refs/heads/main:payload.bin"]) == pointer()
    :ok = GitLFS.verify_object(repo, digest(@lfs_bytes), byte_size(@lfs_bytes))
    {:ok, lfs, _} = GitLFS.open_object(repo, digest(@lfs_bytes), byte_size(@lfs_bytes), :all)
    check_bytes!(lfs, @lfs_bytes)

    {:ok, %{assets: [%{name: "release.bin"} = asset]}} =
      ForgeReleases.get_by_tag(actor, actor.username, @name, @tag)

    true = asset.sha256_digest == digest(@asset_bytes)
    {:ok, _, source} = ForgeReleases.open_asset(actor, actor.username, @name, asset.id)
    check_bytes!(source, @asset_bytes)

    {:ok, %{verified: 2, findings: [], skipped: 0, next_cursor: nil}} =
      ForgeReleases.StorageMaintenance.verify_page()

    IO.puts("recovery check passed refs=#{String.trim(oid)} lfs=1 release_assets=1")
    :ok
  end

  defp drill_owner! do
    db = Fornacast.Repo.config()[:database]

    true =
      db == "fornacast_compose_e2e" or
        Regex.match?(~r/\Afornacast_drill_[a-f0-9]{16}(_restored)?\z/, db)

    ForgeAccounts.get_user_by_username("compose")
  end

  defp write_refs!(path) do
    dir = Path.join(System.tmp_dir!(), "fornacast-drill-" <> Ecto.UUID.generate())
    File.mkdir!(dir)

    try do
      git!(dir, ["init", "--initial-branch=main"])
      File.write!(Path.join(dir, ".gitattributes"), "*.bin filter=lfs diff=lfs merge=lfs -text\n")
      File.write!(Path.join(dir, "payload.bin"), pointer())
      git!(dir, ["add", ".gitattributes", "payload.bin"])

      git!(dir, [
        "-c",
        "user.name=Drill",
        "-c",
        "user.email=drill@example.test",
        "commit",
        "-m",
        "Recovery fixture"
      ])

      git!(dir, ["tag", @tag])
      git!(dir, ["push", path, "refs/heads/main", "refs/tags/" <> @tag])
    after
      File.rm_rf!(dir)
    end
  end

  defp git!(path, args) do
    {out, 0} =
      System.cmd("git", ["-C", path | args],
        env: [{"GIT_CONFIG_NOSYSTEM", "1"}, {"GIT_CONFIG_GLOBAL", "/dev/null"}],
        stderr_to_stdout: true
      )

    out
  end

  defp pointer do
    "version https://git-lfs.github.com/spec/v1\noid sha256:#{digest(@lfs_bytes)}\nsize #{byte_size(@lfs_bytes)}\n"
  end

  defp digest(bytes), do: :crypto.hash(:sha256, bytes) |> Base.encode16(case: :lower)
  defp reader(bytes), do: fn :start, _ -> {:ok, bytes, :done} end

  defp check_bytes!(source, bytes) do
    try do
      {:ok, ^bytes, next} = ForgeBlobs.read(source, 1_024)
      :eof = ForgeBlobs.read(next, 1)
    after
      ForgeBlobs.close(source)
    end
  end
end
