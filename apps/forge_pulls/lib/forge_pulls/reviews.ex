defmodule ForgePulls.ReviewComment do
  use Ecto.Schema

  schema "pull_review_comments" do
    field :review_id, :integer
    field :path, :string
    field :line, :integer
    field :side, :string
    field :body, :string
    timestamps(type: :utc_datetime)
  end
end

defmodule ForgePulls.Review do
  use Ecto.Schema

  schema "pull_reviews" do
    field :pull_request_id, :integer
    field :user_id, :integer
    field :head_sha, :string
    field :base_ref, :string
    field :state, Ecto.Enum, values: [:approved, :changes_requested, :commented]
    field :body, :string
    field :login, :string, virtual: true
    has_many :comments, ForgePulls.ReviewComment, foreign_key: :review_id
    timestamps(type: :utc_datetime)
  end
end

defmodule ForgePulls.Reviews do
  @moduledoc """
  Reviews are append-only and bound to a pull, target ref and exact head commit.
  Only the latest decision per currently eligible writer counts. A general comment
  neither approves nor dismisses a previous decision.
  """
  import Ecto.Query
  alias ForgeAccounts.User
  alias ForgeIssues.Issue
  alias ForgePulls.{PullRequest, Review, ReviewComment}
  alias ForgeRepos.{GitData, BranchProtection}
  alias Fornacast.{Audit, Page, Repo}

  @events %{
    "COMMENT" => :commented,
    "APPROVE" => :approved,
    "REQUEST_CHANGES" => :changes_requested
  }

  def list(repository, pull, viewer, opts \\ []) do
    with {:ok, _} <-
           ForgeRepos.fetch_authorized_repository_by_id(viewer, repository.id, :repository_read),
         true <- pull.repository_id == repository.id do
      query = from r in Review, where: r.pull_request_id == ^pull.id
      page = Keyword.get(opts, :page, 1)
      limit = min(Keyword.get(opts, :per_page, 30), 100)
      order = if Keyword.get(opts, :newest, false), do: :desc, else: :asc

      entries =
        Repo.all(
          from r in query,
            left_join: u in User,
            on: u.id == r.user_id,
            order_by: [{^order, r.id}],
            limit: ^limit,
            offset: ^((page - 1) * limit),
            select_merge: %{login: u.username}
        )
        |> Repo.preload(comments: from(c in ReviewComment, order_by: c.id))

      {:ok,
       %Page{entries: entries, total: Repo.aggregate(query, :count), page: page, per_page: limit}}
    else
      _ -> {:error, :not_found}
    end
  end

  def comments(repository, pull, viewer, opts) do
    with {:ok, _} <-
           ForgeRepos.fetch_authorized_repository_by_id(viewer, repository.id, :repository_read),
         true <- pull.repository_id == repository.id do
      query =
        from c in ReviewComment,
          join: r in Review,
          on: r.id == c.review_id,
          where: r.pull_request_id == ^pull.id

      page = Keyword.fetch!(opts, :page)
      limit = Keyword.fetch!(opts, :per_page)

      entries =
        Repo.all(
          from [c, r] in query,
            left_join: u in User,
            on: u.id == r.user_id,
            order_by: c.id,
            limit: ^limit,
            offset: ^((page - 1) * limit),
            select: {c, r.user_id, u.username, r.head_sha}
        )

      {:ok,
       %Page{entries: entries, total: Repo.aggregate(query, :count), page: page, per_page: limit}}
    else
      _ -> {:error, :not_found}
    end
  end

  def submit(repository, number, %User{id: uid}, attrs, metadata) when is_map(attrs) do
    with %User{state: :active} = actor <- ForgeAccounts.get_user(uid),
         {:ok, repository} <-
           ForgeRepos.fetch_authorized_repository_by_id(actor, repository.id, :repository_read),
         {:ok, pull} <- ForgePulls.get_pull_request(repository, number, actor),
         {:ok, state, body, comments} <- validate(attrs),
         :ok <- eligible(actor, repository, pull.issue, state),
         :ok <- check_commit(attrs["commit_id"], pull.head_sha),
         :ok <- anchors(repository, pull, actor, comments, attrs) do
      ForgeRepos.with_write_fence(repository, :merge, fn path, remaining ->
        with :ok <- verify_head(repository, path, pull, remaining) do
          Repo.transact(fn ->
            with %Issue{state: :open} = issue <-
                   Repo.one(from i in Issue, where: i.id == ^pull.issue_id, lock: "FOR UPDATE"),
                 %PullRequest{merged_at: nil} = current <-
                   Repo.one(from p in PullRequest, where: p.id == ^pull.id, lock: "FOR UPDATE"),
                 true <-
                   {current.head_sha, current.base_ref, current.head_repository_id} ==
                     {pull.head_sha, pull.base_ref, pull.head_repository_id},
                 %User{state: :active} = actor <- ForgeAccounts.get_user(uid),
                 :ok <- eligible(actor, repository, issue, state),
                 {:ok, review} <-
                   Repo.insert(%Review{
                     pull_request_id: pull.id,
                     user_id: uid,
                     head_sha: pull.head_sha,
                     base_ref: pull.base_ref,
                     state: state,
                     body: body
                   }),
                 {:ok, _} <-
                   Audit.record(
                     actor,
                     "pull.reviewed",
                     "pull_request",
                     pull.id,
                     %{
                       "review_id" => review.id,
                       "head_sha" => pull.head_sha,
                       "decision" => Atom.to_string(state),
                       "line_comments" => length(comments)
                     },
                     request_metadata: metadata
                   ) do
              lines =
                Enum.map(comments, fn c ->
                  Repo.insert!(%ReviewComment{
                    review_id: review.id,
                    path: c["path"],
                    side: c["side"] || "RIGHT",
                    line: c["line"],
                    body: c["body"]
                  })
                end)

              {:ok, %{review | comments: lines, login: actor.username}}
            else
              {:error, _} = error -> error
              _ -> {:error, :ref_conflict}
            end
          end)
        end
      end)
    else
      {:error, _} = error -> error
      _ -> {:error, :forbidden}
    end
  end

  def submit(_, _, _, _, _), do: {:error, :forbidden}

  defp verify_head(%{id: id}, path, %{head_repository_id: id} = pull, remaining),
    do: verify_ref(path, pull, remaining)

  defp verify_head(repository, _path, pull, remaining) do
    deadline = System.monotonic_time(:millisecond) + remaining

    with {:ok, head} <-
           ForgeRepos.Fork.public_head(repository, pull.head_repository_id, nil, :repository_read) do
      ForgeRepos.with_repository_read(head, deadline, fn handle ->
        verify_ref(
          ForgeRepos.repository_read_path(handle),
          pull,
          deadline - System.monotonic_time(:millisecond)
        )
      end)
    else
      _ -> {:error, :forbidden}
    end
  end

  defp verify_ref(path, pull, remaining) do
    case GitCore.exact_ref(path, pull.head_ref, deadline_ms: remaining) do
      {:ok, head} when head == pull.head_sha -> :ok
      _ -> {:error, :ref_conflict}
    end
  end

  defp validate(attrs) do
    state = @events[attrs["event"]]
    comments = Map.get(attrs, "comments", [])
    body = Map.get(attrs, "body", "")

    cond do
      is_nil(state) -> invalid("event")
      not is_list(comments) or length(comments) > 50 -> invalid("comments")
      not valid_body?(body) -> invalid("body")
      state != :approved and String.trim(body) == "" and comments == [] -> invalid("body")
      true -> {:ok, state, body, comments}
    end
  end

  defp valid_body?(body),
    do:
      is_binary(body) and byte_size(body) <= 65_536 and String.valid?(body) and
        not String.contains?(body, <<0>>)

  defp invalid(field), do: GitData.invalid("PullRequestReview", field)
  defp check_commit(nil, _), do: :ok
  defp check_commit(head, head), do: :ok
  defp check_commit(_, _), do: {:error, :head_changed}

  def can_decide?(%User{state: :active} = actor, repository, issue) do
    actor.id != author_id(issue) and
      Fornacast.Access.allowed?(actor, :repository_write, repository)
  end

  def can_decide?(_, _, _), do: false

  defp eligible(actor, repository, issue, state) do
    cond do
      issue.state != :open ->
        {:error, :conflict}

      state == :commented and Fornacast.Access.allowed?(actor, :repository_read, repository) ->
        :ok

      can_decide?(actor, repository, issue) ->
        :ok

      true ->
        {:error, :forbidden}
    end
  end

  defp author_id(%{author_user_id: id}) when is_integer(id), do: id

  defp author_id(%{author_github_identity_id: id}) when is_integer(id),
    do: ForgeAccounts.linked_user_id_for_github_identity(id)

  defp author_id(_), do: nil

  # Validate against the same bounded diff page shown by the file viewer. Never
  # accept arbitrary paths or guess positions in a binary or truncated hunk.
  defp anchors(_, _, _, [], _), do: :ok

  defp anchors(repository, pull, actor, comments, attrs) do
    with page when is_integer(page) and page in 1..10_000 <- Map.get(attrs, "diff_page", 1),
         {:ok, files} <-
           ForgePulls.changed_files(repository, pull, actor, page: page, per_page: 100) do
      if Enum.all?(comments, &on_diff?(&1, files.entries)), do: :ok, else: invalid("comments")
    else
      {:error, _} = error -> error
      _ -> invalid("diff_page")
    end
  end

  defp on_diff?(%{"line" => n, "path" => path, "body" => body} = c, files)
       when is_integer(n) and n > 0 and n <= 2_147_483_647 and is_binary(path) do
    side = Map.get(c, "side", "RIGHT")

    valid_body?(body) and String.trim(body) != "" and side in ["LEFT", "RIGHT"] and
      Enum.any?(files, fn file ->
        file.path == path and not file.binary and
          Enum.any?(file.lines || [], fn line ->
            line.type != :hunk and
              if(side == "RIGHT", do: line.new_line, else: line.old_line) == n
          end)
      end)
  end

  defp on_diff?(_, _), do: false

  @doc "Returns inline comment counts for one authorized pull page in a single query."
  def comment_counts([]), do: %{}

  def comment_counts(pull_ids) when is_list(pull_ids) do
    Repo.all(
      from r in Review,
        join: c in ReviewComment,
        on: c.review_id == r.id,
        where: r.pull_request_id in ^pull_ids,
        group_by: r.pull_request_id,
        select: {r.pull_request_id, count(c.id)}
    )
    |> Map.new()
  end

  def allow_merge(repository, id, base_ref, head) do
    case BranchProtection.get(repository, base_ref) do
      nil ->
        :ok

      %{approvals: count} ->
        %{approvals: approved, changes_requested: blocked} =
          summary(repository, id, base_ref, head)

        if approved >= count and blocked == 0, do: :ok, else: {:error, :forbidden}
    end
  end

  def summary(repository, id, base_ref, head) do
    author =
      Repo.one!(
        from p in PullRequest,
          join: i in Issue,
          on: i.id == p.issue_id,
          where: p.repository_id == ^repository.id and p.id == ^id,
          select: i
      )
      |> author_id()

    decisions =
      Repo.all(
        from r in Review,
          where:
            r.pull_request_id == ^id and r.head_sha == ^head and r.base_ref == ^base_ref and
              r.state != :commented,
          distinct: r.user_id,
          order_by: [asc: r.user_id, desc: r.id],
          select: {r.user_id, r.state}
      )
      |> Map.new()

    ids = Map.keys(decisions) -- [author, nil]

    votes =
      ForgeAccounts.get_users(ids)
      |> Enum.filter(
        &(&1.state == :active and Fornacast.Access.allowed?(&1, :repository_write, repository))
      )
      |> Enum.frequencies_by(&decisions[&1.id])

    %{
      approvals: Map.get(votes, :approved, 0),
      changes_requested: Map.get(votes, :changes_requested, 0)
    }
  end
end
