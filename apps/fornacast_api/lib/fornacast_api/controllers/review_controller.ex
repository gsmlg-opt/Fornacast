defmodule FornacastAPI.ReviewController do
  use FornacastAPI, :controller
  alias ForgePulls.Reviews
  alias ForgeRepos.{GitData, BranchProtection}
  alias FornacastAPI.{Authentication, Error, Pagination, RequestBody, Response, URL}
  alias FornacastAPI.Plugs.RequestContext
  plug :fetch_query_params

  @docs "https://docs.github.com/rest/pulls/reviews"

  def reviews(conn, params), do: list(conn, params, :reviews)
  def comments(conn, params), do: list(conn, params, :comments)
  def review(conn, params), do: create(conn, params, :review)
  def comment(conn, params), do: create(conn, params, :comment)

  defp list(conn, params, kind) do
    with {:ok, repo, actor} <- target(conn, params),
         {:ok, n} <- number(params),
         {:ok, pull} <- ForgePulls.get_pull_request(repo, n, actor),
         {:ok, pagination} <- Pagination.parse(conn.query_params),
         {:ok, page} <- read_page(kind, repo, pull, actor, pagination) do
      url = URL.pull(params["owner"], params["repo"], n)
      rows = Enum.map(page.entries, &render_row(&1, url))
      Response.paginated(conn, 200, rows, page, url: url <> "/" <> to_string(kind))
    else
      error -> failure(conn, error)
    end
  end

  defp read_page(:comments, repo, pull, actor, opts),
    do: Reviews.comments(repo, pull, actor, opts)

  defp read_page(:reviews, repo, pull, actor, opts), do: Reviews.list(repo, pull, actor, opts)

  defp create(conn, params, kind) do
    with {:ok, repo, actor} <- target(conn, params),
         {:ok, n} <- number(params),
         {:ok, attrs, conn} <- body(conn),
         {:ok, review} <-
           Reviews.submit(repo, n, actor, to_review(kind, attrs), RequestContext.metadata(conn)) do
      row =
        if kind == :review,
          do: review,
          else: {hd(review.comments), review.user_id, review.login, review.head_sha}

      Response.json(
        conn,
        if(kind == :review, do: 200, else: 201),
        render_row(row, URL.pull(params["owner"], params["repo"], n))
      )
    else
      error -> failure(conn, error)
    end
  end

  defp to_review(:review, attrs), do: attrs

  defp to_review(:comment, attrs) do
    Map.merge(Map.take(attrs, ["commit_id", "diff_page"]), %{
      "event" => "COMMENT",
      "comments" => [attrs]
    })
  end

  defp render_row({line, id, login, sha}, url) do
    %{
      id: line.id,
      pull_request_review_id: line.review_id,
      pull_request_url: url,
      user: user(id, login),
      path: line.path,
      side: line.side,
      line: line.line,
      original_line: line.line,
      commit_id: sha,
      original_commit_id: sha,
      body: line.body,
      created_at: DateTime.to_iso8601(line.inserted_at),
      updated_at: DateTime.to_iso8601(line.updated_at)
    }
  end

  defp render_row(review, url) do
    %{
      id: review.id,
      user: user(review.user_id, review.login),
      body: review.body,
      state: review.state |> to_string() |> String.upcase(),
      submitted_at: DateTime.to_iso8601(review.inserted_at),
      commit_id: review.head_sha,
      pull_request_url: url
    }
  end

  defp user(_, nil), do: nil
  defp user(id, login), do: %{id: id, login: login, url: URL.user(login), type: "User"}

  def protection(conn, %{"branch" => branch} = params) do
    with {:ok, repo, actor} <- target(conn, params),
         {:ok, ref} <- GitData.branch_ref(branch),
         {:ok, rule} <- protect(conn, repo, actor, ref) do
      if conn.method == "DELETE" do
        Response.no_content(conn)
      else
        Response.json(conn, 200, %{
          required_pull_request_reviews: %{
            dismiss_stale_reviews: true,
            required_approving_review_count: rule.approvals
          },
          enforce_admins: %{enabled: true},
          allow_force_pushes: %{enabled: false},
          allow_deletions: %{enabled: false}
        })
      end
    else
      error -> failure(conn, error)
    end
  end

  defp protect(%{method: "GET"}, repo, _actor, ref) do
    case BranchProtection.get(repo, ref) do
      nil -> {:error, :not_found}
      rule -> {:ok, rule}
    end
  end

  defp protect(%{method: "DELETE"} = conn, repo, actor, ref),
    do: BranchProtection.set(actor, repo, ref, :delete, RequestContext.metadata(conn))

  defp protect(conn, repo, actor, ref) do
    with {:ok, attrs, conn} <- body(conn),
         %{"required_approving_review_count" => count} = reviews <-
           attrs["required_pull_request_reviews"],
         true <-
           Map.get(reviews, "dismiss_stale_reviews", true) == true and
             Map.get(attrs, "enforce_admins", true) == true and is_nil(attrs["restrictions"]) and
             is_nil(attrs["required_status_checks"]),
         true <-
           Map.keys(attrs) --
             ~w(required_pull_request_reviews enforce_admins restrictions required_status_checks) ==
             [],
         true <-
           Map.keys(reviews) -- ~w(required_approving_review_count dismiss_stale_reviews) == [] do
      BranchProtection.set(actor, repo, ref, count, RequestContext.metadata(conn))
    else
      {:error, _} = error -> error
      {:error, _, _, _} = error -> error
      _ -> GitData.invalid("BranchProtection", "required_pull_request_reviews")
    end
  end

  defp target(conn, %{"owner" => owner, "repo" => repo}) do
    {actor, key} =
      case conn.assigns[:api_auth] do
        %Authentication{actor: actor, api_key: key} -> {actor, key}
        nil -> {nil, nil}
      end

    with {:ok, repository} <- GitData.authorize_read_target(actor, key, owner, repo, %{}),
         :ok <-
           if(conn.method == "GET",
             do: :ok,
             else: GitData.scope(key, :repository_mutation, repository.visibility)
           ) do
      {:ok, repository, actor}
    end
  end

  defp number(%{"pull_number" => n}) do
    case Integer.parse(n) do
      {i, ""} when i > 0 and i <= 9_223_372_036_854_775_807 -> {:ok, i}
      _ -> {:error, :not_found}
    end
  end

  defp body(conn) do
    case RequestBody.read_json(conn, :ordinary, []) do
      {:ok, attrs, conn} when is_map(attrs) -> {:ok, attrs, conn}
      {:error, _, _, _} = error -> error
      _ -> GitData.invalid("Review", "body")
    end
  end

  defp failure(_, {:error, %Error{} = error, _, conn}), do: Response.error(conn, error)
  defp failure(conn, {:error, %Error{} = error}), do: Response.error(conn, error)
  defp failure(conn, {:error, reason}), do: Response.error(conn, Error.from_domain(reason, @docs))
end
