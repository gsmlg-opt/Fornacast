defmodule GitCore.LocalTransferTest do
  use ExUnit.Case, async: false

  alias GitCore.LocalTransfer

  @moduletag :tmp_dir

  setup %{tmp_dir: tmp} do
    source = Path.join(tmp, "source.git")
    target = Path.join(tmp, "target.git")

    for path <- [source, target] do
      {_, 0} = System.cmd("git", ["init", "--quiet", "--bare", "-b", "main", path])
    end

    tree = git(source, ["hash-object", "-t", "tree", "-w", "/dev/null"])
    oid = git(source, ["commit-tree", tree, "-m", "initial"])

    for ref <- ["heads/main", "heads/feature", "tags/v1", "private/internal"] do
      git(source, ["update-ref", "refs/#{ref}", oid])
    end

    %{source: source, target: target, oid: oid}
  end

  test "the fork copies branch and tag refs and remains independent", context do
    %{source: source, target: target, oid: oid} = context
    assert :ok = LocalTransfer.fork(source, target, nil, deadline())
    assert refs(target) == ~w(refs/heads/feature refs/heads/main refs/tags/v1)
    refute File.exists?(Path.join(target, "objects/info/alternates"))
    refute File.exists?(Path.join(target, "FETCH_HEAD"))
    File.rm_rf!(source)
    assert git(target, ["rev-parse", "HEAD"]) == oid
    assert git(target, ["cat-file", "-t", oid]) == "commit"
  end

  test "default branch only omits tags and other branches", context do
    assert :ok = LocalTransfer.fork(context.source, context.target, "main", deadline())
    assert refs(context.target) == ["refs/heads/main"]
  end

  test "an expired deadline fails before updating a ref", context do
    assert {:error, {:unavailable, :local_transfer}} =
             LocalTransfer.fork(
               context.source,
               context.target,
               nil,
               System.monotonic_time(:millisecond)
             )

    assert refs(context.target) == []
  end

  defp deadline, do: System.monotonic_time(:millisecond) + 10_000

  defp refs(path) do
    git(path, ["for-each-ref", "--format=%(refname)"]) |> String.split()
  end

  defp git(path, args) do
    {result, 0} =
      System.cmd("git", [
        "--git-dir=#{path}",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.test" | args
      ])

    String.trim(result)
  end
end
