defmodule GitCore.CacheRecencyTest do
  use ExUnit.Case, async: true

  alias GitCore.Cache

  @moduletag :cache

  test "access order stays bounded across equal timestamps, invalidation and expiry" do
    time = :atomics.new(1, signed: true)
    clock = fn -> :atomics.get(time, 1) end

    server =
      start_supervised!(
        {Cache, server: nil, clock: clock, max_entries: 128, idle_expiration_ms: 10}
      )

    for i <- 1..128 do
      key = {if(i <= 64, do: "one", else: "two"), i}
      assert {:ok, ^i} = Cache.fetch(key, fn -> {:ok, i} end, server: server)
    end

    :atomics.put(time, 1, 5)

    for _ <- 1..20, i <- 65..96 do
      assert {:ok, ^i} = Cache.fetch({"two", i}, fn -> flunk("cache miss") end, server: server)
    end

    assert_sizes(server, 128)
    assert :ok = Cache.invalidate_repository("one", server: server)
    assert_sizes(server, 64)
    :atomics.put(time, 1, 10)
    assert {:ok, 65} = Cache.fetch({"two", 65}, fn -> flunk("early eviction") end, server: server)
    assert_sizes(server, 32)

    :atomics.put(time, 1, 15)
    assert {:ok, 65} = Cache.fetch({"two", 65}, fn -> flunk("early eviction") end, server: server)
    assert_sizes(server, 1)
    assert :ok = Cache.invalidate_repository("two", server: server)
    assert_sizes(server, 0)
    assert :sys.get_state(server).used_bytes == 0
  end

  defp assert_sizes(server, expected) do
    state = :sys.get_state(server)
    assert state.count == expected
    assert :ets.info(state.table, :size) == expected
    assert :ets.info(state.recency, :size) == expected
  end
end
