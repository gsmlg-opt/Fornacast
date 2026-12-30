# Run with elixir -r apps/git_core/lib/git_core/cache.ex scripts/bench_repository_cache.exs
# Keep payloads structured. Large binaries alone hide the cost of copying ETS terms.
for entries <- [16, 128, 512] do
  {:ok, server} = GitCore.Cache.start_link(server: nil)

  page =
    for n <- 1..32 do
      %{
        name: "entry-#{n}.ex",
        oid: String.pad_leading(Integer.to_string(n), 40, "0"),
        mode: 0o100644
      }
    end

  key = fn n -> {"/bench.git", :tree_history, "oid", "lib", n, 32} end
  miss = fn -> raise "unexpected eviction" end

  for n <- 1..entries do
    {:ok, _} = GitCore.Cache.fetch(key.(n), fn -> {:ok, page} end, server: server)
  end

  ^entries = :sys.get_state(server).count

  times =
    for i <- 1..200 do
      {us, {:ok, ^page}} =
        :timer.tc(GitCore.Cache, :fetch, [key.(rem(i, entries) + 1), miss, [server: server]])

      us
    end
    |> Enum.sort()

  IO.puts(
    "pages=#{entries} hits=200 median_us=#{Enum.at(times, 99)} p95_us=#{Enum.at(times, 189)}"
  )

  GenServer.stop(server)
end
