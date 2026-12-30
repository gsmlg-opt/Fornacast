defmodule FornacastAPI.CollaborationOpenAPITest do
  use ExUnit.Case, async: true

  @file_path Path.expand("../priv/openapi/fornacast-collaboration-v0.13.0.json", __DIR__)
  @operations [
    {"forks", "get", nil, "200", "Repository"},
    {"forks", "post", "ForkInput", "202", "Fork"},
    {"pulls/{pull_number}/files", "get", nil, "200", "PullFile"},
    {"pulls/{pull_number}/commits", "get", nil, "200", "Commit"},
    {"pulls/{pull_number}/reviews", "get", nil, "200", "Review"},
    {"pulls/{pull_number}/reviews", "post", "ReviewInput", "200", "Review"},
    {"pulls/{pull_number}/comments", "get", nil, "200", "Comment"},
    {"pulls/{pull_number}/comments", "post", "CommentInput", "201", "Comment"},
    {"branches/{branch}/protection", "get", nil, "200", "Protection"},
    {"branches/{branch}/protection", "put", "ProtectionInput", "200", "Protection"},
    {"branches/{branch}/protection", "delete", nil, "204", nil}
  ]

  test "extension methods, bodies and successful responses match the collaboration routes" do
    doc = File.read!(@file_path) |> JSON.decode!()
    assert doc["servers"] == [%{"url" => "/api/v3"}]
    routes = Phoenix.Router.routes(FornacastAPI.Router)

    declared =
      for {path, item} <- doc["paths"],
          {method, _} <- item,
          method != "parameters",
          do: {path, method}

    assert length(declared) == length(@operations)

    for {suffix, method, input, status, output} <- @operations do
      path = "/repos/{owner}/{repo}/" <> suffix
      route = "/api/v3" <> Regex.replace(~r/\{(\w+)\}/, path, ":\\1")
      assert Enum.any?(routes, &(&1.path == route and to_string(&1.verb) == method))
      assert {path, method} in declared
      operation = doc["paths"][path][method]
      assert schema(operation["requestBody"]) == reference(input)
      response = Map.fetch!(operation["responses"], status)

      if method == "get" and output != "Protection" do
        assert schema(response) == %{"type" => "array", "items" => reference(output)}
      else
        assert schema(response) == reference(output)
      end
    end
  end

  test "all nested references resolve within the extension" do
    doc = File.read!(@file_path) |> JSON.decode!()
    check_refs(doc, doc)
  end

  defp schema(value), do: get_in(value, ["content", "application/json", "schema"])
  defp reference(nil), do: nil
  defp reference(name), do: %{"$ref" => "#/components/schemas/#{name}"}

  defp check_refs(%{"$ref" => path}, doc) do
    "#/components/" <> rest = path
    assert is_map(get_in(doc["components"], String.split(rest, "/"))), "Missing #{path}"
  end

  defp check_refs(map, doc) when is_map(map), do: check_refs(Map.values(map), doc)
  defp check_refs(list, doc) when is_list(list), do: Enum.each(list, &check_refs(&1, doc))
  defp check_refs(_, _), do: :ok
end
