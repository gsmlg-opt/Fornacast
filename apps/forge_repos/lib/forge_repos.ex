defmodule ForgeRepos do
  @moduledoc """
  Repository lifecycle, storage-path resolution, and repository lookup.
  """

  import Ecto.Query

  alias Ecto.Changeset
  alias Ecto.Multi
  alias ForgeAccounts.{AccountView, Organization, OrganizationMember, User}

  alias ForgeRepos.{
    Collaborator,
    Fork,
    GitWriteOperation,
    Repository,
    RepositoryReadHandle,
    RepositoryView,
    RepositoryWriteReconcilers
  }

  alias Fornacast.{Audit, DomainOutbox, Page, Repo, Storage}

  @repository_permissions [:repository_read, :repository_write, :repository_admin]
  @receive_pack_busy_attempts 12
  @receive_pack_busy_backoff_ms 5
  @zero_oid String.duplicate("0", 40)
  @unsupported_features ~w(
    has_projects
    has_wiki
    has_discussions
    allow_squash_merge
    allow_rebase_merge
  )a

  if Mix.env() == :test do
    @read_phase_hook_key {__MODULE__, :read_phase_hook}

    @doc false
    def with_test_read_phase_hook(hook, fun)
        when is_function(hook, 0) and is_function(fun, 0) do
      previous = Process.get(@read_phase_hook_key)
      Process.put(@read_phase_hook_key, hook)

      try do
        fun.()
      after
        if previous,
          do: Process.put(@read_phase_hook_key, previous),
          else: Process.delete(@read_phase_hook_key)
      end
    end

    defp run_read_phase_hook do
      Process.get(@read_phase_hook_key, fn -> :ok end).()
      :ok
    end
  else
    defp run_read_phase_hook, do: :ok
  end

  @type validation_error :: %{
          required(:resource) => String.t(),
          required(:field) => String.t(),
          required(:code) =>
            :missing | :missing_field | :invalid | :already_exists | :unprocessable | :custom,
          optional(:message) => String.t()
        }

  @type api_error ::
          :not_found
          | :forbidden
          | :git_initializer_unavailable
          | {:conflict, String.t()}
          | {:validation, [validation_error()]}
          | {:unavailable, atom()}

  @spec account_view(User.t() | nil, User.t() | Organization.t()) :: AccountView.t()
  def account_view(actor, %User{kind: :user} = account) do
    counts = directly_owned_repository_counts(account.id)
    private_repos = if same_active_personal_actor?(actor, account), do: counts.private, else: 0

    AccountView.new(account, counts.public, private_repos)
  end

  def account_view(_actor, %Organization{kind: :organization} = account) do
    counts = directly_owned_repository_counts(account.id)
    AccountView.new(account, counts.public, 0)
  end

  @spec fetch_authorized_repository(User.t() | nil, String.t(), String.t(), atom()) ::
          {:ok, Repository.t()} | {:error, :not_found | :forbidden}
  def fetch_authorized_repository(actor, owner_slug, repository_slug, permission)
      when is_binary(owner_slug) and is_binary(repository_slug) and
             permission in @repository_permissions do
    if contains_nul?(owner_slug) or contains_nul?(repository_slug) do
      {:error, :not_found}
    else
      repository =
        ready_repository()
        |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
        |> where(
          [_repository, owner],
          owner.state == :active and owner.kind in [:user, :organization]
        )
        |> where([_repository, owner], owner.username == ^normalize_account_slug(owner_slug))
        |> where(
          [repository, _owner],
          repository.slug == ^Repository.normalize_slug(repository_slug)
        )
        |> select([repository, _owner], repository)
        |> Repo.one()

      authorize_fetched_repository(actor, repository, permission)
    end
  end

  def fetch_authorized_repository(_actor, _owner_slug, _repository_slug, _permission),
    do: {:error, :forbidden}

  @spec fetch_authorized_repository_by_id(User.t() | nil, pos_integer(), atom()) ::
          {:ok, Repository.t()} | {:error, :not_found | :forbidden}
  def fetch_authorized_repository_by_id(actor, repository_id, permission)
      when is_integer(repository_id) and repository_id > 0 and
             permission in @repository_permissions do
    repository =
      ready_repository()
      |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
      |> where(
        [repository, owner],
        repository.id == ^repository_id and owner.state == :active and
          owner.kind in [:user, :organization]
      )
      |> select([repository, _owner], repository)
      |> Repo.one()

    authorize_fetched_repository(actor, repository, permission)
  end

  def fetch_authorized_repository_by_id(_actor, _repository_id, _permission),
    do: {:error, :forbidden}

  @spec fetch_importing_repository(pos_integer()) ::
          {:ok, Repository.t()} | {:error, :not_found}
  def fetch_importing_repository(repository_id)
      when is_integer(repository_id) and repository_id > 0 do
    repository =
      Repository
      |> where(
        [repository],
        repository.id == ^repository_id and repository.lifecycle == :importing and
          is_nil(repository.deleted_at)
      )
      |> Repo.one()

    case repository do
      %Repository{} = repository -> {:ok, repository}
      nil -> {:error, :not_found}
    end
  end

  def fetch_importing_repository(_repository_id), do: {:error, :not_found}

  @doc "Fetches a live repository owned by the given organization."
  @spec fetch_organization_repository(pos_integer(), pos_integer()) ::
          {:ok, Repository.t()} | {:error, :not_found}
  def fetch_organization_repository(organization_id, repository_id)
      when is_integer(organization_id) and organization_id > 0 and is_integer(repository_id) and
             repository_id > 0 do
    repository =
      Repository
      |> where(
        [repository],
        repository.id == ^repository_id and repository.owner_user_id == ^organization_id and
          repository.lifecycle in [:importing, :synchronizing, :ready] and
          is_nil(repository.deleted_at)
      )
      |> Repo.one()

    case repository do
      %Repository{} = repository -> {:ok, repository}
      nil -> {:error, :not_found}
    end
  end

  def fetch_organization_repository(_organization_id, _repository_id),
    do: {:error, :not_found}

  @doc "Fetches a live repository by its immutable local identity."
  @spec fetch_live_repository(pos_integer()) ::
          {:ok, Repository.t()} | {:error, :not_found}
  def fetch_live_repository(repository_id) when is_integer(repository_id) and repository_id > 0 do
    repository =
      Repository
      |> where(
        [repository],
        repository.id == ^repository_id and
          repository.lifecycle in [:importing, :synchronizing, :ready] and
          is_nil(repository.deleted_at)
      )
      |> Repo.one()

    case repository do
      %Repository{} = repository -> {:ok, repository}
      nil -> {:error, :not_found}
    end
  end

  def fetch_live_repository(_repository_id), do: {:error, :not_found}

  @spec repository_view(User.t() | nil, Repository.t()) ::
          {:ok, RepositoryView.t()} | {:error, :not_found | {:unavailable, atom()}}
  def repository_view(actor, %Repository{id: repository_id}) when is_integer(repository_id) do
    actor = canonical_read_actor(actor)

    case load_repository_contexts([repository_id], actor) do
      %{^repository_id => context} -> build_repository_view(actor, context)
      %{} -> {:error, :not_found}
    end
  end

  def repository_view(_actor, %Repository{}), do: {:error, :not_found}

  @spec list_accessible_repository_views(User.t(), keyword()) ::
          {:ok, Page.t(RepositoryView.t())} | {:error, api_error()}
  def list_accessible_repository_views(actor, opts \\ [])

  def list_accessible_repository_views(%User{} = actor, opts) when is_list(opts) do
    with {:ok, actor} <- active_actor(actor),
         {:ok, params} <- validate_accessible_list_options(opts) do
      query = accessible_repository_query(actor, params)
      load_repository_view_page(actor, query, params)
    end
  end

  def list_accessible_repository_views(_actor, _opts), do: {:error, :forbidden}

  @spec list_account_repository_views(
          User.t() | nil,
          User.t() | Organization.t(),
          keyword()
        ) :: {:ok, Page.t(RepositoryView.t())} | {:error, api_error()}
  def list_account_repository_views(actor, account, opts \\ []) when is_list(opts) do
    with {:ok, actor} <- optional_active_actor(actor),
         {:ok, account} <- active_typed_account(account),
         {:ok, params} <- validate_account_list_options(account, actor, opts) do
      query = account_repository_query(actor, account, params)
      load_repository_view_page(actor, query, params)
    end
  end

  @spec create_api_repository(User.t(), User.t() | Organization.t(), map(), map()) ::
          {:ok, Repository.t()} | {:error, api_error()}
  def create_api_repository(%User{} = actor, owner, attrs, request_metadata)
      when is_map(attrs) and is_map(request_metadata) do
    with {:ok, actor} <- active_actor(actor),
         {:ok, owner_ref} <- owner_reference(owner),
         {:ok, _authorization} <- authorize_repository_create(Repo, actor, owner_ref),
         {:ok, params} <- normalize_api_create(attrs) do
      storage_path = generate_storage_path(owner_ref.id, params.slug)

      result =
        Multi.new()
        |> Multi.run(:authorization, fn repo, _changes ->
          authorize_repository_create(repo, actor, owner_ref)
        end)
        |> Multi.insert(:repository, fn %{authorization: %{owner: authorized_owner}} ->
          %Repository{owner_user_id: authorized_owner.id, storage_path: storage_path}
          |> Repository.api_create_changeset(Map.delete(params, :auto_init))
        end)
        |> DomainOutbox.record_multi(:outbox_event, fn %{repository: repository} ->
          repository_event_attrs(repository, "repository.created", request_metadata)
        end)
        |> Multi.run(:storage, fn _repo, %{repository: repository} ->
          init_repository_storage(repository)
        end)
        |> Audit.record_multi(
          :audit,
          actor,
          "repository.created",
          "repository",
          fn %{repository: repository} -> repository.id end,
          fn %{repository: repository, authorization: %{owner: authorized_owner}} ->
            %{
              "owner" => authorized_owner.username,
              "name" => repository.slug,
              "visibility" => to_string(repository.visibility),
              "result" => "success"
            }
          end,
          request_metadata: safe_request_metadata(request_metadata)
        )
        |> Repo.transaction()

      with {:ok, repository} <- map_create_api_result(result, storage_path) do
        if params.auto_init,
          do: ForgeRepos.GitWrites.initialize_repository(actor, repository, request_metadata),
          else: {:ok, repository}
      end
    end
  end

  def create_api_repository(_actor, _owner, _attrs, _request_metadata),
    do: {:error, :forbidden}

  @doc "Copies public refs into a new, independently owned bare repository before publication."
  def fork_repository(%User{} = actor, %Repository{} = source, owner, attrs, metadata)
      when is_map(attrs) and is_map(metadata) do
    with {:ok, actor} <- active_actor(actor),
         {:ok, owner_ref} <- owner_reference(owner),
         {:ok, _} <- authorize_repository_create(Repo, actor, owner_ref),
         {:ok, parent} <- fork_source(actor, source),
         {:ok, only_default} <- boolean_attr(attrs, :default_branch_only, false),
         {:ok, params} <-
           normalize_api_create(%{
             name: Map.get(attrs, "name", Map.get(attrs, :name, parent.slug)),
             visibility: to_string(parent.visibility),
             default_branch: parent.default_branch
           }) do
      storage = generate_storage_path(owner_ref.id, params.slug)

      changeset =
        Repository.api_create_changeset(
          %Repository{
            owner_user_id: owner_ref.id,
            storage_path: storage,
            last_pushed_at: parent.last_pushed_at
          },
          Map.delete(params, :auto_init)
        )

      with {:ok, target} <- Changeset.apply_action(changeset, :insert) do
        result =
          with_repository_read(parent, System.monotonic_time(:millisecond) + 60_000, fn handle ->
            with {:ok, target_path} <- init_repository_storage(target),
                 :ok <-
                   GitCore.LocalTransfer.fork(
                     repository_read_path(handle),
                     target_path,
                     if(only_default, do: parent.default_branch),
                     System.monotonic_time(:millisecond) + 60_000
                   ) do
              publish_fork(actor, parent, owner_ref, changeset, only_default, metadata)
            else
              _ -> {:error, {:unavailable, :storage_unavailable}}
            end
          end)

        case result do
          {:ok, repo} ->
            {:ok, repo}

          {:error, _} = error ->
            cleanup_generated_storage(storage)
            error
        end
      else
        {:error, errors} -> {:error, {:validation, repository_changeset_errors(errors)}}
      end
    end
  end

  def fork_repository(_, _, _, _, _), do: {:error, :forbidden}

  defp fork_source(actor, source) do
    with {:ok, parent} <- fetch_authorized_repository_by_id(actor, source.id, :repository_read),
         true <- parent.generation == source.generation and parent.visibility == source.visibility,
         true <-
           parent.visibility == :public or
             Fornacast.Access.allowed?(actor, :repository_admin, parent) do
      {:ok, parent}
    else
      false -> {:error, :forbidden}
      {:error, _} = error -> error
    end
  end

  defp publish_fork(actor, parent, owner_ref, changeset, only_default, metadata) do
    Multi.new()
    |> Multi.run(:authorization, fn repo, _ ->
      with {:ok, authorized} <- authorize_repository_create(repo, actor, owner_ref),
           %Repository{} <-
             repo.one(from row in Repository, where: row.id == ^parent.id, lock: "FOR SHARE"),
           {:ok, current} <- fork_source(authorized.actor, parent),
           true <-
             current.write_version == parent.write_version and
               current.default_branch == parent.default_branch do
        {:ok, authorized}
      else
        {:error, _} = error -> error
        _ -> {:error, {:conflict, "Source changed during fork"}}
      end
    end)
    |> Multi.insert(:repository, changeset)
    |> Multi.run(:fork, fn repo, %{repository: child} ->
      Fork.insert(repo, parent, child, only_default)
    end)
    |> DomainOutbox.record_multi(:outbox_event, fn %{repository: child} ->
      repository_event_attrs(child, "repository.created", metadata)
    end)
    |> Audit.record_multi(
      :audit,
      actor,
      "repository.forked",
      "repository",
      fn %{repository: child} -> child.id end,
      %{"parent_id" => parent.id, "result" => "success"},
      request_metadata: safe_request_metadata(metadata)
    )
    |> Repo.transaction()
    |> case do
      {:ok, %{repository: repo}} ->
        {:ok, repo}

      {:error, :authorization, reason, _} ->
        {:error, reason}

      {:error, :repository, %Changeset{} = errors, _} ->
        {:error, {:validation, repository_changeset_errors(errors)}}

      _ ->
        {:error, {:unavailable, :storage_unavailable}}
    end
  end

  def list_forks(actor, source, opts) do
    with {:ok, parent} <- fetch_authorized_repository_by_id(actor, source.id, :repository_read),
         {:ok, page} <- positive_integer(Keyword.get(opts, :page, 1)),
         {:ok, per_page} <- positive_integer(Keyword.get(opts, :per_page, 30)),
         true <- per_page <= 100,
         sort when sort in ["newest", "oldest"] <- Keyword.get(opts, :sort, "newest") do
      query =
        visible_forks(
          [parent.id],
          canonical_read_actor(actor),
          Keyword.get(opts, :visibility_ceiling, :all)
        )

      load_repository_view_page(actor, query, %{
        page: page,
        per_page: per_page,
        sort: :created,
        direction: if(sort == "newest", do: :desc, else: :asc)
      })
    else
      {:error, _} = error -> error
      _ -> validation_result("sort", :invalid)
    end
  end

  @spec update_api_repository(User.t(), Repository.t(), map(), map()) ::
          {:ok, Repository.t()} | {:error, api_error()}
  def update_api_repository(actor, repository, attrs, request_metadata) do
    update_api_repository(actor, repository, attrs, request_metadata, [])
  end

  @doc false
  def sync_github_repository_metadata(input), do: ForgeRepos.RepositoryMetadataSync.apply(input)

  @doc false
  def lock_repository_for_sync(repository_id)
      when is_integer(repository_id) and repository_id > 0 do
    if Repo.in_transaction?() do
      case Repo.one(
             from repository in Repository,
               where:
                 repository.id == ^repository_id and
                   repository.lifecycle in [:ready, :synchronizing] and
                   is_nil(repository.deleted_at),
               lock: "FOR UPDATE"
           ) do
        %Repository{} = repository -> {:ok, repository}
        nil -> {:error, :not_found}
      end
    else
      {:error, :transaction_required}
    end
  end

  def lock_repository_for_sync(_repository_id), do: {:error, :invalid_argument}

  @doc false
  def validate_sync_default_branch(%Repository{} = repository, branch) when is_binary(branch) do
    changeset = Repository.api_update_changeset(repository, %{default_branch: branch})

    if changeset.valid? do
      validate_changed_default_branch(repository, branch, changeset)
      |> case do
        {:ok, _changeset} -> :ok
        {:error, reason} -> {:error, reason}
      end
    else
      {:error, :invalid_default_branch}
    end
  end

  def validate_sync_default_branch(_repository, _branch), do: {:error, :invalid_default_branch}

  @spec update_api_repository(User.t(), Repository.t(), map(), map(), keyword()) ::
          {:ok, Repository.t()} | {:error, api_error()}
  def update_api_repository(
        %User{} = actor,
        %Repository{id: repository_id},
        attrs,
        request_metadata,
        opts
      )
      when is_integer(repository_id) and is_map(attrs) and is_map(request_metadata) and
             is_list(opts) do
    required_permission = update_permission(attrs)

    with {:ok, actor} <- active_actor(actor),
         {:ok, _repository} <-
           authorize_repository_update(Repo, actor, repository_id, required_permission),
         {:ok, expected_visibility} <- expected_visibility_option(opts),
         {:ok, params} <- normalize_api_update(attrs) do
      Multi.new()
      |> Multi.run(:visibility_guard, fn repo, _changes ->
        guard_repository_visibility(repo, repository_id, expected_visibility)
      end)
      |> Multi.run(:authorization, fn repo, _changes ->
        authorize_repository_update(repo, actor, repository_id, required_permission)
      end)
      |> Multi.run(:validation, fn _repo, %{authorization: repository} ->
        validate_repository_update(repository, params)
      end)
      |> Multi.update(:repository, fn %{validation: changeset} -> changeset end)
      |> DomainOutbox.record_multi(:outbox_event, fn %{repository: repository} ->
        repository_event_attrs(repository, "repository.updated", request_metadata)
      end)
      |> Audit.record_multi(
        :audit,
        actor,
        "repository.updated",
        "repository",
        fn %{repository: repository} -> repository.id end,
        fn %{repository: repository} ->
          %{
            "name" => repository.slug,
            "visibility" => to_string(repository.visibility),
            "result" => "success"
          }
        end,
        request_metadata: safe_request_metadata(request_metadata)
      )
      |> Repo.transaction()
      |> map_update_api_result()
    end
  end

  def update_api_repository(_actor, _repository, _attrs, _request_metadata, _opts),
    do: {:error, :forbidden}

  def list_owner_repositories(%{id: owner_user_id}) do
    ready_repository()
    |> where([repo], repo.owner_user_id == ^owner_user_id)
    |> order_by([repo], asc: repo.slug)
    |> Repo.all()
  end

  def list_accessible_repositories(%User{} = user) do
    owner_ids =
      [user | ForgeAccounts.list_user_organizations(user)]
      |> Enum.map(& &1.id)

    ready_repository()
    |> where([repo], repo.owner_user_id in ^owner_ids)
    |> order_by([repo], asc: repo.slug)
    |> Repo.all()
  end

  def create_repository(owner, attrs) when is_map(attrs) do
    attrs = normalize_create_attrs(attrs)
    owner_id = owner_account_id!(owner)
    storage_path = generate_storage_path(owner_id, attrs.slug)

    changeset =
      %Repository{owner_user_id: owner_id, storage_path: storage_path}
      |> Repository.create_changeset(attrs)

    Multi.new()
    |> Multi.insert(:repository, changeset)
    |> DomainOutbox.record_multi(:outbox_event, fn %{repository: repository} ->
      repository_event_attrs(repository, "repository.created")
    end)
    |> Multi.run(:storage, fn _repo, %{repository: repository} ->
      init_repository_storage(repository)
    end)
    |> Repo.transaction()
    |> case do
      {:ok, %{repository: repository}} -> {:ok, repository}
      {:error, :storage, reason, %{repository: repository}} -> cleanup_storage(repository, reason)
      {:error, _step, reason, _changes} -> {:error, reason}
    end
  end

  defp repository_event_attrs(%Repository{} = repository, event_type, metadata \\ %{}) do
    %{
      event_id: Ecto.UUID.generate(),
      aggregate_type: "repository",
      aggregate_id: Integer.to_string(repository.id),
      event_type: event_type,
      origin: :fornacast,
      causation_id:
        metadata_value(metadata, :causation_id) || metadata_value(metadata, :request_id),
      correlation_id: metadata_value(metadata, :correlation_id),
      payload: %{
        "repository_id" => repository.id,
        "owner_id" => repository.owner_user_id,
        "slug" => repository.slug,
        "visibility" => Atom.to_string(repository.visibility),
        "default_branch" => repository.default_branch,
        "generation" => repository.generation
      }
    }
  end

  defp metadata_value(metadata, key) when is_map(metadata) do
    Map.get(metadata, key) || Map.get(metadata, Atom.to_string(key))
  end

  @doc false
  @spec create_import_shadow(Multi.t(), Multi.name(), pos_integer(), map()) :: Multi.t()
  def create_import_shadow(%Multi{} = multi, key, owner_id, attrs)
      when is_integer(owner_id) and owner_id > 0 and is_map(attrs) do
    with {:ok, item_id} <- positive_integer(Map.get(attrs, :item_id)),
         {:ok, generation} <- positive_integer(Map.get(attrs, :generation)) do
      internal_slug = import_shadow_slug(item_id)
      storage_path = generate_storage_path(owner_id, internal_slug)

      multi
      |> Multi.run({key, :owner}, fn repo, _changes ->
        case repo.get_by(User, id: owner_id, state: :active) do
          %User{kind: kind} = owner when kind in [:user, :organization] -> {:ok, owner}
          _missing -> {:error, :invalid_owner}
        end
      end)
      |> Multi.insert(key, fn _changes ->
        %Repository{}
        |> Repository.import_changeset(%{
          owner_user_id: owner_id,
          slug: internal_slug,
          name: "GitHub import #{item_id}",
          visibility: :private,
          storage_path: storage_path,
          lifecycle: :importing,
          generation: generation
        })
      end)
    else
      _invalid -> Multi.error(multi, key, :invalid_shadow)
    end
  end

  def create_import_shadow(%Multi{} = multi, key, _owner_id, _attrs),
    do: Multi.error(multi, key, :invalid_shadow)

  @publication_spec_keys [
    :hidden_repository_id,
    :expected_internal_slug,
    :storage_path,
    :shadow_write_version,
    :owner_user_id,
    :slug,
    :name,
    :description,
    :visibility,
    :default_branch,
    :has_issues,
    :allow_merge_commit,
    :generation,
    :timestamp
  ]
  @replacement_spec_keys [
    :repository_id,
    :owner_user_id,
    :slug,
    :storage_path,
    :generation,
    :write_version,
    :updated_at,
    :last_pushed_at
  ]

  @doc false
  @spec publish_import_shadow(Multi.t(), Multi.name(), User.t(), map(), map() | nil) ::
          Multi.t()
  def publish_import_shadow(
        %Multi{} = multi,
        key,
        %User{id: actor_id},
        publication_spec,
        expected_replacement
      )
      when is_integer(actor_id) and actor_id > 0 and is_map(publication_spec) and
             (is_nil(expected_replacement) or is_map(expected_replacement)) do
    if exact_map_keys?(publication_spec, @publication_spec_keys) and
         (is_nil(expected_replacement) or
            exact_map_keys?(expected_replacement, @replacement_spec_keys)) do
      multi
      |> Multi.run({key, :authorization}, fn repo, _changes ->
        authorize_import_publication(repo, actor_id, publication_spec.owner_user_id)
      end)
      |> Multi.run(key, fn repo, _changes ->
        mutate_import_shadow(repo, publication_spec, expected_replacement)
      end)
    else
      Multi.error(multi, key, :destination_changed)
    end
  end

  def publish_import_shadow(%Multi{} = multi, key, _actor, _spec, _replacement),
    do: Multi.error(multi, key, :destination_changed)

  @doc false
  def publish_organization_import_shadow(
        %Multi{} = multi,
        key,
        organization_id,
        spec,
        replacement,
        authorize
      )
      when is_integer(organization_id) and organization_id > 0 and is_map(spec) and
             is_function(authorize, 1) do
    if exact_map_keys?(spec, @publication_spec_keys) and spec.owner_user_id == organization_id and
         (is_nil(replacement) or
            (is_map(replacement) and exact_map_keys?(replacement, @replacement_spec_keys) and
               replacement.owner_user_id == organization_id)) do
      multi
      |> Multi.run({key, :authorization}, fn repo, _changes ->
        with %User{kind: :organization, state: :active} = organization <-
               repo.one(
                 from owner in User, where: owner.id == ^organization_id, lock: "FOR SHARE"
               ),
             :ok <- authorize.(repo) do
          {:ok, organization}
        else
          _ -> {:error, :destination_changed}
        end
      end)
      |> Multi.run(key, fn repo, _changes -> mutate_import_shadow(repo, spec, replacement) end)
    else
      Multi.error(multi, key, :destination_changed)
    end
  end

  if Mix.env() == :test do
    @import_publication_hook_key {__MODULE__, :import_publication_hook}
    @import_namespace_hook_key {__MODULE__, :import_namespace_hook}

    @doc false
    def with_test_after_import_tombstone_hook(hook, fun)
        when is_function(hook, 1) and is_function(fun, 0) do
      previous = Process.get(@import_publication_hook_key)
      Process.put(@import_publication_hook_key, hook)

      try do
        fun.()
      after
        if is_nil(previous),
          do: Process.delete(@import_publication_hook_key),
          else: Process.put(@import_publication_hook_key, previous)
      end
    end

    @doc false
    def with_test_after_import_namespace_check_hook(hook, fun)
        when is_function(hook, 1) and is_function(fun, 0) do
      previous = Process.get(@import_namespace_hook_key)
      Process.put(@import_namespace_hook_key, hook)

      try do
        fun.()
      after
        if is_nil(previous),
          do: Process.delete(@import_namespace_hook_key),
          else: Process.put(@import_namespace_hook_key, previous)
      end
    end

    defp after_import_tombstone(repository) do
      case Process.get(@import_publication_hook_key) do
        hook when is_function(hook, 1) -> hook.(repository)
        nil -> :ok
      end
    end

    defp after_import_namespace_check(spec) do
      case Process.get(@import_namespace_hook_key) do
        hook when is_function(hook, 1) -> hook.(spec)
        nil -> :ok
      end
    end
  else
    defp after_import_tombstone(_repository), do: :ok
    defp after_import_namespace_check(_spec), do: :ok
  end

  defp authorize_import_publication(repo, actor_id, owner_id) do
    actor_query =
      from actor in User,
        where: actor.id == ^actor_id and actor.kind == :user and actor.state == :active

    owner_query =
      from owner in User,
        where:
          owner.id == ^owner_id and owner.state == :active and
            owner.kind in [:user, :organization]

    with %User{} = actor <- actor_query |> publication_lock() |> repo.one(),
         %User{} = owner <- owner_query |> publication_lock() |> repo.one(),
         true <- import_destination_authorized?(repo, actor, owner) do
      {:ok, %{actor: actor, owner: owner}}
    else
      _changed -> {:error, :destination_changed}
    end
  end

  defp import_destination_authorized?(_repo, %User{id: id}, %User{id: id, kind: :user}), do: true

  defp import_destination_authorized?(repo, %User{id: actor_id}, %User{
         id: organization_id,
         kind: :organization
       }) do
    membership_query =
      from membership in OrganizationMember,
        where:
          membership.user_id == ^actor_id and
            membership.organization_id == ^organization_id and membership.role == :owner

    not is_nil(membership_query |> publication_lock() |> repo.one())
  end

  defp import_destination_authorized?(_repo, _actor, _owner), do: false

  defp mutate_import_shadow(repo, spec, expected_replacement) do
    ids =
      [spec.hidden_repository_id, expected_replacement && expected_replacement.repository_id]
      |> Enum.reject(&is_nil/1)
      |> Enum.sort()

    repositories =
      Repository
      |> where([repository], repository.id in ^ids)
      |> order_by([repository], asc: repository.id)
      |> publication_lock()
      |> repo.all()

    shadow = Enum.find(repositories, &(&1.id == spec.hidden_repository_id))

    replaced =
      if expected_replacement,
        do: Enum.find(repositories, &(&1.id == expected_replacement.repository_id)),
        else: nil

    with :ok <- validate_import_shadow(repo, shadow, spec),
         :ok <- validate_import_target(repo, replaced, expected_replacement, spec),
         :ok <- validate_import_namespace(repo, spec, expected_replacement),
         :ok <- after_import_namespace_check(spec),
         {:ok, collaborators} <- locked_import_collaborators(repo, replaced),
         {:ok, tombstoned} <- tombstone_import_target(repo, replaced, spec.timestamp),
         :ok <- after_import_tombstone(tombstoned),
         :ok <- copy_import_collaborators(repo, collaborators, shadow.id, spec.timestamp),
         {:ok, published} <- activate_import_shadow(repo, shadow, spec) do
      {:ok,
       %{
         repository: published,
         replaced: tombstoned,
         collaborator_count: length(collaborators)
       }}
    else
      {:error, :destination_changed} -> {:error, :destination_changed}
      {:error, %Changeset{}} -> {:error, :destination_changed}
      {:error, _reason} -> {:error, :persistence_unavailable}
      _changed -> {:error, :destination_changed}
    end
  rescue
    error ->
      if import_namespace_collision?(error),
        do: {:error, :destination_changed},
        else: reraise(error, __STACKTRACE__)
  end

  defp validate_import_shadow(repo, %Repository{} = shadow, spec) do
    collaborators? =
      repo.exists?(
        from collaborator in Collaborator,
          where: collaborator.repository_id == ^shadow.id
      )

    if shadow.owner_user_id == spec.owner_user_id and
         shadow.slug == spec.expected_internal_slug and shadow.storage_path == spec.storage_path and
         shadow.write_version == spec.shadow_write_version and shadow.write_version == 0 and
         shadow.lifecycle == :importing and is_nil(shadow.deleted_at) and
         valid_canonical_import_shadow?(shadow, spec.expected_internal_slug) and
         is_nil(shadow.storage_reclaimed_at) and not collaborators? do
      :ok
    else
      {:error, :destination_changed}
    end
  end

  defp validate_import_shadow(_repo, _shadow, _spec), do: {:error, :destination_changed}

  defp valid_canonical_import_shadow?(shadow, internal_slug) do
    case Regex.run(~r/\Aimport-([1-9][0-9]*)-[0-9a-f]{24}\z/, internal_slug) do
      [_slug, item_id] ->
        shadow.name == "GitHub import #{item_id}" and shadow.description == nil and
          shadow.visibility == :private and shadow.default_branch == "main" and
          shadow.has_issues == true and shadow.allow_merge_commit == true and
          is_nil(shadow.last_pushed_at)

      _invalid ->
        false
    end
  end

  defp validate_import_target(_repo, nil, nil, %{generation: 1}), do: :ok

  defp validate_import_target(_repo, %Repository{} = target, expected, spec)
       when is_map(expected) do
    if target.id == expected.repository_id and target.owner_user_id == expected.owner_user_id and
         target.owner_user_id == spec.owner_user_id and target.slug == expected.slug and
         target.slug == spec.slug and target.storage_path == expected.storage_path and
         target.generation == expected.generation and spec.generation == target.generation + 1 and
         target.write_version == expected.write_version and
         target.updated_at == expected.updated_at and
         target.last_pushed_at == expected.last_pushed_at and target.lifecycle == :ready and
         is_nil(target.deleted_at) and is_nil(target.storage_reclaimed_at) do
      :ok
    else
      {:error, :destination_changed}
    end
  end

  defp validate_import_target(_repo, _target, _expected, _spec),
    do: {:error, :destination_changed}

  defp validate_import_namespace(repo, spec, expected_replacement) do
    allowed_ids =
      [spec.hidden_repository_id, expected_replacement && expected_replacement.repository_id]
      |> Enum.reject(&is_nil/1)

    conflict =
      Repository
      |> where(
        [repository],
        repository.owner_user_id == ^spec.owner_user_id and repository.slug == ^spec.slug and
          is_nil(repository.deleted_at) and repository.id not in ^allowed_ids
      )
      |> order_by([repository], asc: repository.id)
      |> publication_lock()
      |> repo.one()

    if is_nil(conflict), do: :ok, else: {:error, :destination_changed}
  end

  defp import_namespace_collision?(error) do
    postgres = Map.get(error, :postgres) || %{}

    constraint =
      (Map.get(error, :constraint) || Map.get(postgres, :constraint) ||
         Map.get(postgres, "constraint"))
      |> to_string()
      |> String.downcase()

    message = Exception.message(error) |> String.downcase()

    String.contains?(constraint, "repositories_owner_user_id_slug") or
      String.contains?(message, "repositories_owner_user_id_slug") or
      (String.contains?(message, "unique") and
         String.contains?(message, "repositories.owner_user_id") and
         String.contains?(message, "repositories.slug"))
  rescue
    _error -> false
  end

  defp locked_import_collaborators(_repo, nil), do: {:ok, []}

  defp locked_import_collaborators(repo, %Repository{id: repository_id}) do
    collaborators =
      Collaborator
      |> where([collaborator], collaborator.repository_id == ^repository_id)
      |> order_by([collaborator], asc: collaborator.user_id)
      |> publication_lock()
      |> repo.all()

    {:ok, collaborators}
  end

  defp tombstone_import_target(_repo, nil, _timestamp), do: {:ok, nil}

  defp tombstone_import_target(repo, %Repository{} = repository, timestamp) do
    changeset = Repository.import_tombstone_changeset(repository, timestamp)

    query =
      from candidate in Repository,
        where:
          candidate.id == ^repository.id and
            candidate.owner_user_id == ^repository.owner_user_id and
            candidate.slug == ^repository.slug and
            candidate.storage_path == ^repository.storage_path and
            candidate.generation == ^repository.generation and
            candidate.write_version == ^repository.write_version and
            candidate.updated_at == ^repository.updated_at and candidate.lifecycle == :ready and
            is_nil(candidate.deleted_at)

    query = nullable_last_pushed(query, repository.last_pushed_at)

    case repo.update_all(query,
           set: [lifecycle: :tombstoned, deleted_at: timestamp, updated_at: repository.updated_at]
         ) do
      {1, _rows} ->
        {:ok,
         %{
           Ecto.Changeset.apply_changes(changeset)
           | updated_at: repository.updated_at
         }}

      {0, _rows} ->
        {:error, :destination_changed}
    end
  end

  defp copy_import_collaborators(repo, collaborators, repository_id, timestamp) do
    Enum.reduce_while(collaborators, :ok, fn collaborator, :ok ->
      changeset =
        Collaborator.changeset(%Collaborator{}, %{
          repository_id: repository_id,
          user_id: collaborator.user_id,
          role: collaborator.role
        })
        |> Changeset.put_change(:inserted_at, timestamp)
        |> Changeset.put_change(:updated_at, timestamp)

      case repo.insert(changeset) do
        {:ok, _copied} -> {:cont, :ok}
        {:error, reason} -> {:halt, {:error, reason}}
      end
    end)
  end

  defp activate_import_shadow(repo, shadow, spec) do
    attrs =
      Map.take(
        spec,
        ~w(owner_user_id slug name description visibility default_branch has_issues allow_merge_commit generation)a
      )

    changeset = Repository.import_publication_changeset(shadow, attrs)

    if changeset.valid? do
      published = Ecto.Changeset.apply_changes(changeset)

      query =
        from candidate in Repository,
          where:
            candidate.id == ^shadow.id and candidate.owner_user_id == ^shadow.owner_user_id and
              candidate.slug == ^shadow.slug and candidate.storage_path == ^shadow.storage_path and
              candidate.generation == ^shadow.generation and
              candidate.write_version == ^shadow.write_version and
              candidate.updated_at == ^shadow.updated_at and candidate.lifecycle == :importing and
              is_nil(candidate.deleted_at) and is_nil(candidate.last_pushed_at)

      updates =
        published
        |> Map.from_struct()
        |> Map.take(
          ~w(owner_user_id slug name description visibility default_branch has_issues allow_merge_commit lifecycle generation deleted_at)a
        )
        |> Map.put(:updated_at, spec.timestamp)
        |> Map.to_list()

      case repo.update_all(query, set: updates) do
        {1, _rows} -> {:ok, %{published | updated_at: spec.timestamp}}
        {0, _rows} -> {:error, :destination_changed}
      end
    else
      {:error, changeset}
    end
  end

  defp nullable_last_pushed(query, nil),
    do: where(query, [repository], is_nil(repository.last_pushed_at))

  defp nullable_last_pushed(query, last_pushed_at),
    do: where(query, [repository], repository.last_pushed_at == ^last_pushed_at)

  defp exact_map_keys?(map, expected) when is_map(map),
    do: Enum.sort(Map.keys(map)) == Enum.sort(expected)

  defp publication_lock(query) do
    if turso_adapter?(), do: query, else: lock(query, "FOR UPDATE")
  end

  def get_repository(owner_slug, repo_slug) when is_binary(owner_slug) and is_binary(repo_slug) do
    with %User{id: owner_user_id} <- ForgeAccounts.get_account_by_username(owner_slug) do
      ready_repository()
      |> where([repo], repo.owner_user_id == ^owner_user_id)
      |> where([repo], repo.slug == ^Repository.normalize_slug(repo_slug))
      |> Repo.one()
    end
  end

  def repository_owner(%Repository{owner_user_id: owner_user_id}) do
    ForgeAccounts.get_account(owner_user_id)
  end

  def resolve_git_path(path) when is_binary(path) do
    with {:ok, owner, repo} <- parse_git_path(path),
         %Repository{} = repository <- get_repository(owner, repo) do
      {:ok, repository}
    else
      _ -> {:error, :not_found}
    end
  end

  def storage_path(%Repository{storage_path: storage_path}), do: storage_path

  def absolute_storage_path(%Repository{} = repository) do
    repository.storage_path
    |> Storage.repository_path!()
  end

  @spec open_repository_read(Repository.t(), integer()) ::
          {:ok, RepositoryReadHandle.t()}
          | {:error, :not_found | :deadline_exceeded | :unavailable}
  def open_repository_read(
        %Repository{id: repository_id, generation: generation} = repository,
        absolute_deadline_ms
      )
      when is_integer(repository_id) and repository_id > 0 and is_integer(generation) and
             generation > 0 and is_integer(absolute_deadline_ms) do
    case GitCore.RepositoryReadLimiter.acquire_read(repository_id, absolute_deadline_ms) do
      {:ok, lease} ->
        case reload_read_repository(repository) do
          {:ok, reloaded} ->
            case safe_absolute_storage_path(reloaded) do
              {:ok, path} ->
                {:ok, %RepositoryReadHandle{repository: reloaded, path: path, lease: lease}}

              {:error, _reason} ->
                GitCore.RepositoryReadLimiter.release(lease)
                {:error, :unavailable}
            end

          {:error, reason} ->
            GitCore.RepositoryReadLimiter.release(lease)
            {:error, reason}
        end

      {:error, reason} ->
        {:error, reason}
    end
  end

  def open_repository_read(%Repository{}, _absolute_deadline_ms),
    do: {:error, :not_found}

  @spec close_repository_read(RepositoryReadHandle.t()) :: :ok
  def close_repository_read(%RepositoryReadHandle{lease: lease}) do
    GitCore.RepositoryReadLimiter.release(lease)
  end

  @spec with_repository_read(Repository.t(), integer(), (RepositoryReadHandle.t() -> result)) ::
          result | {:error, atom()}
        when result: term()
  def with_repository_read(%Repository{} = repository, absolute_deadline_ms, fun)
      when is_integer(absolute_deadline_ms) and is_function(fun, 1) do
    case open_repository_read(repository, absolute_deadline_ms) do
      {:ok, handle} ->
        try do
          :ok = run_read_phase_hook()
          fun.(handle)
        after
          close_repository_read(handle)
        end

      {:error, _reason} = error ->
        error
    end
  end

  @spec repository_read_repository(RepositoryReadHandle.t()) :: Repository.t()
  def repository_read_repository(%RepositoryReadHandle{repository: repository}), do: repository

  @spec repository_read_path(RepositoryReadHandle.t()) :: Path.t()
  def repository_read_path(%RepositoryReadHandle{path: path}), do: path

  defp with_repository_reads(repositories, absolute_deadline_ms, fun) do
    ordered_repositories = repositories |> Enum.uniq_by(& &1.id) |> Enum.sort_by(& &1.id)

    case acquire_repository_reads(ordered_repositories, absolute_deadline_ms, []) do
      {:ok, grants} ->
        case reload_repository_reads(grants) do
          {:ok, handles} ->
            try do
              :ok = run_read_phase_hook()
              fun.(handles)
            after
              Enum.each(handles, &close_repository_read/1)
            end

          {:error, reason} ->
            Enum.each(grants, fn {_repository, lease} ->
              GitCore.RepositoryReadLimiter.release(lease)
            end)

            {:error, reason}
        end

      {:error, reason} ->
        {:error, reason}
    end
  end

  defp acquire_repository_reads([], _deadline, grants), do: {:ok, Enum.reverse(grants)}

  defp acquire_repository_reads([repository | rest], deadline, grants) do
    case GitCore.RepositoryReadLimiter.acquire_read(repository.id, deadline) do
      {:ok, lease} ->
        acquire_repository_reads(rest, deadline, [{repository, lease} | grants])

      {:error, reason} ->
        Enum.each(grants, fn {_repository, lease} ->
          GitCore.RepositoryReadLimiter.release(lease)
        end)

        {:error, reason}
    end
  end

  defp reload_repository_reads([]), do: {:ok, []}

  defp reload_repository_reads(grants) do
    expected =
      Map.new(grants, fn {repository, _lease} -> {repository.id, repository.generation} end)

    reloaded =
      Repository
      |> where(
        [repository],
        repository.id in ^Map.keys(expected) and repository.lifecycle == :ready and
          is_nil(repository.deleted_at) and is_nil(repository.storage_reclaimed_at)
      )
      |> Repo.all()
      |> Map.new(&{&1.id, &1})

    Enum.reduce_while(grants, {:ok, []}, fn {input, lease}, {:ok, handles} ->
      case Map.fetch(reloaded, input.id) do
        {:ok, %{generation: generation} = repository} when generation == input.generation ->
          case safe_absolute_storage_path(repository) do
            {:ok, path} ->
              handle = %RepositoryReadHandle{repository: repository, path: path, lease: lease}
              {:cont, {:ok, [handle | handles]}}

            {:error, _reason} ->
              {:halt, {:error, :unavailable}}
          end

        _missing_or_changed ->
          {:halt, {:error, :not_found}}
      end
    end)
    |> case do
      {:ok, handles} -> {:ok, Enum.reverse(handles)}
      {:error, reason} -> {:error, reason}
    end
  end

  @spec with_write_fence(
          Repository.t(),
          :ref | :content | :merge | :tag | :receive_pack,
          (Path.t(), non_neg_integer() -> term())
        ) :: term()
  def with_write_fence(%Repository{id: repository_id} = repository, class, fun)
      when is_integer(repository_id) and
             class in [:ref, :content, :merge, :tag, :receive_pack] and
             is_function(fun, 2) do
    with_repository_fence(repository, class, fun, :writer)
  end

  @spec with_import_publication_fence(
          Repository.t(),
          :ref | :content | :merge | :tag | :receive_pack,
          (Path.t(), non_neg_integer() -> term())
        ) :: term()
  def with_import_publication_fence(
        %Repository{id: repository_id} = repository,
        class,
        fun
      )
      when is_integer(repository_id) and
             class in [:ref, :content, :merge, :tag, :receive_pack] and
             is_function(fun, 2) do
    with_repository_fence(repository, class, fun, :publication)
  end

  defp with_repository_fence(repository, class, fun, mismatch_mode) do
    absolute_deadline = System.monotonic_time(:millisecond) + write_deadline(class)

    case GitCore.RepositoryWriteLimiter.acquire(repository.id, absolute_deadline) do
      {:ok, lease} ->
        try do
          with {:ok, repository} <- reload_fenced_repository(repository),
               {:ok, repository_path} <- safe_absolute_storage_path(repository),
               :ok <-
                 RepositoryWriteReconcilers.reconcile_locked(
                   repository,
                   repository_path,
                   absolute_deadline
                 ) do
            remaining = max(absolute_deadline - System.monotonic_time(:millisecond), 0)
            fun.(repository_path, remaining)
          else
            {:error, :stale_repository} -> fence_mismatch(mismatch_mode)
            {:error, :storage_unavailable} -> {:error, {:unavailable, :storage}}
            {:error, :unavailable} -> {:error, {:unavailable, :write_fence}}
          end
        after
          GitCore.RepositoryWriteLimiter.release(lease)
        end

      {:error, :timeout} ->
        {:error, {:unavailable, :write_timeout}}

      {:error, :unavailable} ->
        {:error, {:unavailable, :write_limiter}}
    end
  end

  defp reload_fenced_repository(%Repository{id: repository_id, generation: generation})
       when is_integer(repository_id) and repository_id > 0 and is_integer(generation) and
              generation > 0 do
    repository =
      Repository
      |> where(
        [repository],
        repository.id == ^repository_id and repository.generation == ^generation and
          repository.lifecycle == :ready and is_nil(repository.deleted_at)
      )
      |> Repo.one()

    if repository, do: {:ok, repository}, else: {:error, :stale_repository}
  end

  defp reload_fenced_repository(%Repository{}), do: {:error, :stale_repository}

  defp reload_read_repository(%Repository{id: repository_id, generation: generation}) do
    repository =
      Repository
      |> where(
        [repository],
        repository.id == ^repository_id and repository.generation == ^generation and
          repository.lifecycle == :ready and is_nil(repository.deleted_at) and
          is_nil(repository.storage_reclaimed_at)
      )
      |> Repo.one()

    if repository, do: {:ok, repository}, else: {:error, :not_found}
  end

  defp fence_mismatch(:writer), do: {:error, {:unavailable, :stale_repository}}
  defp fence_mismatch(:publication), do: {:error, :destination_changed}

  defp write_deadline(class) when class in [:ref, :tag], do: GitCore.Limits.get(:ref_deadline_ms)

  defp write_deadline(class) when class in [:content, :merge, :receive_pack],
    do: GitCore.Limits.get(:content_deadline_ms)

  defp safe_absolute_storage_path(%Repository{} = repository) do
    {:ok, absolute_storage_path(repository)}
  rescue
    File.Error -> {:error, :storage_unavailable}
    ArgumentError -> {:error, :storage_unavailable}
    FunctionClauseError -> {:error, :storage_unavailable}
  end

  def empty?(%Repository{} = repository) do
    with_repository_read(repository, repository_read_deadline(), fn handle ->
      handle |> repository_read_path() |> GitCore.empty?()
    end)
  end

  def mark_pushed(%Repository{} = repository, pushed_at \\ DateTime.utc_now()) do
    pushed_at = DateTime.truncate(pushed_at, :second)
    mark_pushed(repository, pushed_at, mark_pushed_now(), @receive_pack_busy_attempts)
  end

  if Mix.env() == :test do
    @mark_pushed_clock_key {__MODULE__, :mark_pushed_clock}
    @mark_pushed_after_update_hook_key {__MODULE__, :mark_pushed_after_update_hook}

    @doc false
    def with_test_mark_pushed_clock(clock, fun)
        when is_function(clock, 0) and is_function(fun, 0) do
      previous = Process.get(@mark_pushed_clock_key)
      Process.put(@mark_pushed_clock_key, clock)

      try do
        fun.()
      after
        if previous == nil,
          do: Process.delete(@mark_pushed_clock_key),
          else: Process.put(@mark_pushed_clock_key, previous)
      end
    end

    @doc false
    def with_test_mark_pushed_after_update_hook(hook, fun)
        when is_function(hook, 0) and is_function(fun, 0) do
      previous = Process.get(@mark_pushed_after_update_hook_key)
      Process.put(@mark_pushed_after_update_hook_key, hook)

      try do
        fun.()
      after
        if previous == nil,
          do: Process.delete(@mark_pushed_after_update_hook_key),
          else: Process.put(@mark_pushed_after_update_hook_key, previous)
      end
    end

    defp mark_pushed_now do
      case Process.get(@mark_pushed_clock_key) do
        clock when is_function(clock, 0) -> clock.()
        nil -> DateTime.utc_now()
      end
      |> DateTime.truncate(:second)
    end

    defp mark_pushed_after_update do
      case Process.get(@mark_pushed_after_update_hook_key) do
        hook when is_function(hook, 0) -> hook.()
        nil -> :ok
      end
    end
  else
    defp mark_pushed_now, do: DateTime.utc_now(:second)
    defp mark_pushed_after_update, do: :ok
  end

  defp mark_pushed(repository, pushed_at, updated_at, attempts_remaining) do
    query =
      from candidate in Repository,
        where:
          candidate.id == ^repository.id and candidate.generation == ^repository.generation and
            candidate.lifecycle == :ready and is_nil(candidate.deleted_at)

    Multi.new()
    |> Multi.update_all(:mutation, query,
      set: [last_pushed_at: pushed_at, updated_at: updated_at],
      inc: [write_version: 1]
    )
    |> Multi.run(:mutation_guard, fn _repo, %{mutation: mutation} ->
      case mutation do
        {1, _rows} -> {:ok, :updated}
        {0, _rows} -> {:error, :stale_repository}
      end
    end)
    |> Multi.run(:after_update, fn _repo, _changes ->
      mark_pushed_after_update()
      {:ok, :complete}
    end)
    |> Multi.run(:repository, fn repo, _changes ->
      case repo.one(query) do
        %Repository{} = updated -> {:ok, updated}
        nil -> {:error, :stale_repository}
      end
    end)
    |> Repo.transaction()
    |> case do
      {:ok, %{repository: updated}} ->
        {:ok, updated}

      {:error, _step, :stale_repository, _changes} ->
        {:error, :stale_repository}

      {:error, _step, _reason, _changes} ->
        {:error, :unavailable}
    end
  rescue
    error in Turso.Error ->
      if turso_adapter?() and error.code == :busy and attempts_remaining > 1 do
        attempt = @receive_pack_busy_attempts - attempts_remaining + 1
        Process.sleep(attempt * @receive_pack_busy_backoff_ms)
        mark_pushed(repository, pushed_at, updated_at, attempts_remaining - 1)
      else
        {:error, :unavailable}
      end
  end

  @spec prepare_receive_pack_operations(
          User.t(),
          Repository.t(),
          String.t(),
          [tuple()],
          integer()
        ) ::
          {:ok, [GitWriteOperation.t()]}
          | {:error, :conflict | :invalid | :stale_repository | :unavailable}
  def prepare_receive_pack_operations(
        %User{id: actor_id, kind: :user, state: :active},
        %Repository{id: repository_id, generation: generation} = repository,
        request_id,
        commands,
        absolute_deadline
      )
      when is_integer(repository_id) and repository_id > 0 and is_integer(generation) and
             generation > 0 and is_integer(actor_id) and actor_id > 0 and is_binary(request_id) and
             byte_size(request_id) in 1..255 and is_list(commands) and commands != [] and
             is_integer(absolute_deadline) do
    prepare_git_operations(
      repository,
      actor_id,
      request_id,
      commands,
      absolute_deadline,
      :receive_pack
    )
  end

  def prepare_receive_pack_operations(_, _, _, _, _), do: {:error, :invalid}

  @doc "Prepares recovery evidence for inbound branch/tag writes without emitting a local push event."
  @spec prepare_inbound_git_operations(User.t(), Repository.t(), String.t(), [tuple()], integer()) ::
          {:ok, [GitWriteOperation.t()]} | {:error, atom()}
  def prepare_inbound_git_operations(
        %User{id: actor_id, kind: :user, state: :active},
        %Repository{id: repository_id, generation: generation} = repository,
        request_id,
        commands,
        absolute_deadline
      )
      when is_integer(repository_id) and repository_id > 0 and is_integer(generation) and
             generation > 0 and is_integer(actor_id) and actor_id > 0 and is_binary(request_id) and
             byte_size(request_id) in 1..255 and is_list(commands) and commands != [] and
             is_integer(absolute_deadline) do
    prepare_git_operations(
      repository,
      actor_id,
      request_id,
      commands,
      absolute_deadline,
      :inbound
    )
  end

  def prepare_inbound_git_operations(_, _, _, _, _), do: {:error, :invalid}

  @doc false
  def prepare_organization_inbound_git_operations(
        organization_id,
        %Repository{} = repository,
        request_id,
        commands,
        deadline,
        authorize,
        audit_actor_id
      )
      when is_integer(organization_id) and organization_id > 0 and is_function(authorize, 1) and
             is_binary(request_id) and byte_size(request_id) in 1..255 and is_list(commands) and
             commands != [] and is_integer(deadline) do
    Repo.transact(fn ->
      with %User{kind: :organization, state: :active} <-
             Repo.one(from owner in User, where: owner.id == ^organization_id, lock: "FOR SHARE"),
           %Repository{owner_user_id: ^organization_id} <- Repo.get(Repository, repository.id),
           :ok <- authorize.(Repo) do
        prepare_git_operations(
          repository,
          audit_actor_id,
          request_id,
          commands,
          deadline,
          :inbound
        )
      else
        _ -> {:error, :stale_repository}
      end
    end)
  end

  def prepare_organization_inbound_git_operations(_, _, _, _, _, _, _), do: {:error, :invalid}

  defp prepare_git_operations(repository, actor_id, request_id, commands, absolute_deadline, kind) do
    with :ok <- validate_receive_pack_command_count(commands),
         :ok <- receive_pack_deadline(absolute_deadline),
         {:ok, operation_attrs} <-
           receive_pack_operation_attrs(
             repository,
             actor_id,
             request_id,
             commands,
             absolute_deadline,
             kind
           ) do
      multi =
        Multi.new()
        |> Multi.run(:repository, fn repo, _changes ->
          fetch_receive_pack_repository(repo, repository)
        end)
        |> Multi.run(:operations, fn repo, _changes ->
          insert_receive_pack_operations(repo, operation_attrs, absolute_deadline)
        end)

      multi
      |> transact_receive_pack(@receive_pack_busy_attempts, absolute_deadline)
      |> case do
        {:ok, %{operations: operations}} ->
          case receive_pack_deadline(absolute_deadline) do
            :ok -> {:ok, operations}
            {:error, :unavailable} = error -> error
          end

        {:error, _step, reason, _changes} ->
          {:error, reason}
      end
    end
  end

  @spec receive_pack_operation_statuses([GitWriteOperation.t()]) ::
          {:ok, [{String.t(), String.t(), nil | String.t()}]} | {:error, :unavailable}
  def receive_pack_operation_statuses([%GitWriteOperation{} | _] = operations) do
    ids = Enum.map(operations, & &1.id)

    if Enum.all?(ids, &(is_integer(&1) and &1 > 0)) and length(Enum.uniq(ids)) == length(ids) do
      persisted_by_id =
        GitWriteOperation
        |> where([operation], operation.id in ^ids)
        |> Repo.all()
        |> Map.new(&{&1.id, &1})

      operations
      |> Enum.reduce_while({:ok, []}, fn expected, {:ok, statuses} ->
        case Map.fetch(persisted_by_id, expected.id) do
          {:ok, persisted} ->
            case receive_pack_terminal_status(expected, persisted) do
              {:ok, status} -> {:cont, {:ok, [status | statuses]}}
              {:error, :unavailable} = error -> {:halt, error}
            end

          :error ->
            {:halt, {:error, :unavailable}}
        end
      end)
      |> case do
        {:ok, statuses} -> {:ok, Enum.reverse(statuses)}
        {:error, :unavailable} = error -> error
      end
    else
      {:error, :unavailable}
    end
  end

  def receive_pack_operation_statuses(_operations), do: {:error, :unavailable}

  defp validate_receive_pack_command_count(commands) do
    limit = GitCore.Limits.get(:receive_pack_commands)

    commands
    |> Enum.reduce_while(0, fn _command, count ->
      if count < limit, do: {:cont, count + 1}, else: {:halt, :too_many}
    end)
    |> case do
      count when is_integer(count) -> :ok
      :too_many -> {:error, :unavailable}
    end
  end

  if Mix.env() == :test do
    @receive_pack_transaction_hook_key {__MODULE__, :receive_pack_transaction_hook}

    @doc false
    def with_test_receive_pack_transaction_hook(hook, fun)
        when is_function(hook, 2) and is_function(fun, 0) do
      previous = Process.get(@receive_pack_transaction_hook_key)
      Process.put(@receive_pack_transaction_hook_key, hook)

      try do
        fun.()
      after
        if previous == nil,
          do: Process.delete(@receive_pack_transaction_hook_key),
          else: Process.put(@receive_pack_transaction_hook_key, previous)
      end
    end

    defp execute_receive_pack_transaction(multi, timeout) do
      case Process.get(@receive_pack_transaction_hook_key) do
        hook when is_function(hook, 2) -> hook.(multi, timeout)
        nil -> Repo.transaction(multi, timeout: timeout)
      end
    end
  else
    defp execute_receive_pack_transaction(multi, timeout),
      do: Repo.transaction(multi, timeout: timeout)
  end

  defp receive_pack_operation_attrs(
         repository,
         actor_id,
         request_id,
         commands,
         absolute_deadline,
         kind
       ) do
    commands
    |> Enum.reduce_while({:ok, [], MapSet.new()}, fn
      {old_oid, new_oid, target_ref}, {:ok, attrs, refs}
      when is_binary(old_oid) and is_binary(new_oid) and is_binary(target_ref) ->
        case receive_pack_deadline(absolute_deadline) do
          :ok ->
            if MapSet.member?(refs, target_ref) do
              {:halt, {:error, :invalid}}
            else
              operation_attrs = %{
                repository_id: repository.id,
                actor_user_id: actor_id,
                request_id: request_id,
                kind: inbound_operation_kind(kind, old_oid),
                state: :prepared,
                target_ref: target_ref,
                expected_oid: normalize_receive_pack_expected_oid(old_oid),
                proposed_oid: String.downcase(new_oid),
                result_blob_oid: nil,
                failure_reason: nil,
                lease_owner: nil,
                lease_expires_at: nil,
                lock_version: 0
              }

              changeset = GitWriteOperation.changeset(%GitWriteOperation{}, operation_attrs)

              if changeset.valid? do
                {:cont, {:ok, [operation_attrs | attrs], MapSet.put(refs, target_ref)}}
              else
                {:halt, {:error, :invalid}}
              end
            end

          {:error, :unavailable} = error ->
            {:halt, error}
        end

      _invalid, _acc ->
        {:halt, {:error, :invalid}}
    end)
    |> case do
      {:ok, attrs, _refs} -> {:ok, Enum.reverse(attrs)}
      {:error, _reason} = error -> error
    end
  end

  defp normalize_receive_pack_expected_oid(@zero_oid), do: nil
  defp normalize_receive_pack_expected_oid(oid), do: String.downcase(oid)

  defp inbound_operation_kind(:receive_pack, _old_oid), do: :receive_pack
  defp inbound_operation_kind(:inbound, @zero_oid), do: :ref_create
  defp inbound_operation_kind(:inbound, _old_oid), do: :ref_update

  defp fetch_receive_pack_repository(repo, repository) do
    query =
      from candidate in Repository,
        where:
          candidate.id == ^repository.id and candidate.generation == ^repository.generation and
            candidate.lifecycle == :ready and is_nil(candidate.deleted_at)

    case repo.one(query) do
      %Repository{} = repository -> {:ok, repository}
      nil -> {:error, :stale_repository}
    end
  end

  defp insert_receive_pack_operations(repo, operation_attrs, absolute_deadline) do
    operation_attrs
    |> Enum.reduce_while({:ok, []}, fn attrs, {:ok, operations} ->
      case receive_pack_deadline(absolute_deadline) do
        :ok ->
          changeset = GitWriteOperation.changeset(%GitWriteOperation{}, attrs)

          case repo.insert(changeset) do
            {:ok, operation} -> {:cont, {:ok, [operation | operations]}}
            {:error, %Changeset{}} -> {:halt, {:error, :conflict}}
          end

        {:error, :unavailable} = error ->
          {:halt, error}
      end
    end)
    |> case do
      {:ok, operations} -> {:ok, Enum.reverse(operations)}
      {:error, _reason} = error -> error
    end
  rescue
    error in Turso.Error -> reraise error, __STACKTRACE__
  end

  defp transact_receive_pack(multi, attempts_remaining, absolute_deadline) do
    case receive_pack_timeout(absolute_deadline) do
      {:ok, timeout} ->
        case execute_receive_pack_transaction(multi, timeout) do
          :busy -> retry_receive_pack_transaction(multi, attempts_remaining, absolute_deadline)
          result -> result
        end

      {:error, :unavailable} ->
        receive_pack_transaction_error()
    end
  rescue
    error in Turso.Error ->
      if error.code == :busy do
        retry_receive_pack_transaction(multi, attempts_remaining, absolute_deadline)
      else
        receive_pack_transaction_error()
      end
  end

  defp retry_receive_pack_transaction(multi, attempts_remaining, absolute_deadline) do
    remaining = absolute_deadline - System.monotonic_time(:millisecond)

    if turso_adapter?() and attempts_remaining > 1 and remaining > 1 do
      attempt = @receive_pack_busy_attempts - attempts_remaining + 1
      backoff = min(attempt * @receive_pack_busy_backoff_ms, remaining - 1)
      Process.sleep(backoff)
      transact_receive_pack(multi, attempts_remaining - 1, absolute_deadline)
    else
      receive_pack_transaction_error()
    end
  end

  defp receive_pack_terminal_status(expected, persisted) do
    if receive_pack_operation_identity?(expected, persisted) do
      case persisted.state do
        :bookkeeping_complete -> {:ok, {persisted.target_ref, "ok", nil}}
        :failed -> {:ok, {persisted.target_ref, "ng", "Git receive-pack failed"}}
        _nonterminal -> {:error, :unavailable}
      end
    else
      {:error, :unavailable}
    end
  end

  defp receive_pack_operation_identity?(expected, persisted) do
    persisted.id == expected.id and persisted.repository_id == expected.repository_id and
      persisted.actor_user_id == expected.actor_user_id and
      persisted.request_id == expected.request_id and persisted.kind == :receive_pack and
      persisted.target_ref == expected.target_ref and
      persisted.expected_oid == expected.expected_oid and
      persisted.proposed_oid == expected.proposed_oid
  end

  defp receive_pack_timeout(absolute_deadline) do
    case absolute_deadline - System.monotonic_time(:millisecond) do
      remaining when remaining > 0 -> {:ok, remaining}
      _expired -> {:error, :unavailable}
    end
  end

  defp receive_pack_deadline(absolute_deadline) do
    case receive_pack_timeout(absolute_deadline) do
      {:ok, _remaining} -> :ok
      {:error, :unavailable} = error -> error
    end
  end

  defp receive_pack_transaction_error,
    do: {:error, :operations, :unavailable, %{}}

  defp turso_adapter? do
    Application.get_env(:fornacast, :database_adapter) in ["libsql", "turso"]
  end

  def ssh_clone_url(%Repository{} = repository, owner, actor \\ nil) do
    port = Fornacast.Config.ssh_port()
    host = Fornacast.Config.ssh_host()
    port_segment = if port == 22, do: "", else: ":#{port}"
    ssh_username = ssh_username(owner, actor)

    "ssh://#{ssh_username}@#{host}#{port_segment}/#{owner.username}/#{repository.slug}.git"
  end

  def http_clone_url(%Repository{} = repository, owner) do
    base_uri = URI.parse(Fornacast.Config.base_url())

    %URI{
      base_uri
      | path: "/#{owner.username}/#{repository.slug}.git",
        query: nil,
        fragment: nil,
        userinfo: nil
    }
    |> URI.to_string()
  end

  def parse_git_path(path) do
    path = String.trim(path)

    with false <- String.starts_with?(path, "/"),
         false <- String.contains?(path, ["..", "\\", "\0", ";", "&", "|", "`", "$", "(", ")"]),
         true <- String.ends_with?(path, ".git"),
         [owner, repo_with_suffix] <- String.split(path, "/", parts: 2),
         repo <- String.trim_trailing(repo_with_suffix, ".git"),
         true <- valid_git_path_segment?(owner),
         true <- valid_git_path_segment?(repo) do
      {:ok, owner, repo}
    else
      _ -> {:error, :invalid_path}
    end
  end

  def collaborator_role(%User{id: user_id}, %Repository{id: repository_id}) do
    ForgeRepos.Collaborator
    |> where([collaborator], collaborator.repository_id == ^repository_id)
    |> where([collaborator], collaborator.user_id == ^user_id)
    |> select([collaborator], collaborator.role)
    |> Repo.one()
  end

  def collaborator_roles(user_ids, %Repository{id: repository_id}) when is_list(user_ids) do
    ForgeRepos.Collaborator
    |> where(
      [collaborator],
      collaborator.repository_id == ^repository_id and
        collaborator.user_id in ^Enum.uniq(user_ids)
    )
    |> select([collaborator], {collaborator.user_id, collaborator.role})
    |> Repo.all()
    |> Map.new()
  end

  defp directly_owned_repository_counts(owner_id) do
    counts =
      ready_repository()
      |> where([repository], repository.owner_user_id == ^owner_id)
      |> group_by([repository], repository.visibility)
      |> select([repository], {repository.visibility, count(repository.id)})
      |> Repo.all()
      |> Map.new()

    %{public: Map.get(counts, :public, 0), private: Map.get(counts, :private, 0)}
  end

  defp same_active_personal_actor?(
         %User{id: actor_id, kind: :user},
         %User{id: actor_id, kind: :user}
       ) do
    Repo.exists?(
      from user in User,
        where: user.id == ^actor_id and user.kind == :user and user.state == :active
    )
  end

  defp same_active_personal_actor?(_actor, _account), do: false

  defp authorize_fetched_repository(_actor, nil, _permission), do: {:error, :not_found}

  defp authorize_fetched_repository(actor, %Repository{} = repository, permission) do
    actor = canonical_read_actor(actor)

    case Fornacast.Access.authorize(actor, permission, repository) do
      :ok ->
        {:ok, repository}

      {:error, :unauthorized} ->
        case Fornacast.Access.authorize(actor, :repository_read, repository) do
          :ok -> {:error, :forbidden}
          {:error, :unauthorized} -> {:error, :not_found}
        end
    end
  end

  defp build_repository_view(actor, %{repository: repository, owner: owner} = context) do
    result =
      with :ok <- mask_repository_read(actor, context) do
        with_repository_read(repository, repository_read_deadline(), fn handle ->
          build_repository_view_with_handle(actor, context, owner, handle)
        end)
      end

    normalize_repository_view_result(result)
  end

  defp build_repository_view_with_handle(actor, context, owner, handle) do
    with {:ok, bytes} <- GitCore.repository_disk_usage(repository_read_path(handle)) do
      {:ok,
       %RepositoryView{
         repository: repository_read_repository(handle),
         owner: owner,
         permissions: repository_permissions(actor, context),
         fork: context.fork,
         forks_count: context.forks_count,
         size_kib: div(bytes + 1023, 1024)
       }}
    end
  end

  defp normalize_repository_view_result(result) do
    case result do
      {:error, %GitCore.Error{kind: kind}} -> {:error, {:unavailable, kind}}
      {:error, :not_found} -> {:error, :not_found}
      {:error, _reason} -> {:error, {:unavailable, :storage_unavailable}}
      result -> result
    end
  end

  defp mask_repository_read(actor, context) do
    if context_authorized?(actor, :repository_read, context),
      do: :ok,
      else: {:error, :not_found}
  end

  defp repository_permissions(actor, context) do
    %{
      admin: context_authorized?(actor, :repository_admin, context),
      push: context_authorized?(actor, :repository_write, context),
      pull: context_authorized?(actor, :repository_read, context)
    }
  end

  defp context_authorized?(
         %User{role: :admin, state: :active},
         _permission,
         _context
       ),
       do: true

  defp context_authorized?(
         %User{id: actor_id, kind: :user, state: :active},
         _permission,
         %{
           repository: %Repository{owner_user_id: actor_id},
           owner: %User{kind: :user}
         }
       ),
       do: true

  defp context_authorized?(
         _actor,
         :repository_read,
         %{repository: %Repository{visibility: :public}}
       ),
       do: true

  defp context_authorized?(%User{state: :active}, permission, context) do
    organization_role_allows?(context.owner, context.organization_role, permission) or
      collaborator_role_allows?(context.collaborator_role, permission)
  end

  defp context_authorized?(_actor, _permission, _context), do: false

  defp organization_role_allows?(%Organization{}, :owner, _permission), do: true

  defp organization_role_allows?(%Organization{}, :member, :repository_read), do: true
  defp organization_role_allows?(_owner, _role, _permission), do: false

  defp collaborator_role_allows?(:admin, _permission), do: true

  defp collaborator_role_allows?(:write, permission),
    do: permission in [:repository_read, :repository_write]

  defp collaborator_role_allows?(:read, :repository_read), do: true
  defp collaborator_role_allows?(_role, _permission), do: false

  defp canonical_read_actor(%User{id: actor_id, kind: :user}) when is_integer(actor_id) do
    Repo.get_by(User, id: actor_id, kind: :user, state: :active)
  end

  defp canonical_read_actor(_actor), do: nil

  @doc "Returns a composable query of repositories readable by the current active actor."
  def readable_repository_ids_query(actor) do
    with {:ok, actor} <- active_actor(actor) do
      candidates =
        ready_repository()
        |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
        |> where([_repository, owner], owner.state == :active)
        |> select([repository], repository.id)

      {:ok, visible_repository_ids(candidates, actor, :all)}
    end
  end

  defp active_actor(%User{id: actor_id, kind: :user}) when is_integer(actor_id) do
    case Repo.get_by(User, id: actor_id, kind: :user, state: :active) do
      %User{} = actor -> {:ok, actor}
      nil -> {:error, :forbidden}
    end
  end

  defp active_actor(_actor), do: {:error, :forbidden}

  defp optional_active_actor(nil), do: {:ok, nil}
  defp optional_active_actor(%User{} = actor), do: active_actor(actor)
  defp optional_active_actor(_actor), do: {:error, :forbidden}

  defp active_typed_account(%User{id: account_id, kind: :user}) when is_integer(account_id) do
    case Repo.get_by(User, id: account_id, kind: :user, state: :active) do
      %User{} = account -> {:ok, account}
      nil -> {:error, :not_found}
    end
  end

  defp active_typed_account(%Organization{id: account_id, kind: :organization})
       when is_integer(account_id) do
    case Repo.get_by(Organization,
           id: account_id,
           kind: :organization,
           state: :active
         ) do
      %Organization{} = account -> {:ok, account}
      nil -> {:error, :not_found}
    end
  end

  defp active_typed_account(_account), do: {:error, :not_found}

  defp normalize_account_slug(value) do
    value
    |> String.trim()
    |> String.downcase()
  end

  defp validate_accessible_list_options(opts) do
    with {:ok, page} <- pagination_option(opts, :page, 1, 1, :infinity),
         {:ok, per_page} <- pagination_option(opts, :per_page, 30, 1, 100),
         {:ok, visibility_ceiling} <-
           enum_option(opts, :visibility_ceiling, :all, [:public, :all]),
         {:ok, visibility} <- enum_option(opts, :visibility, :all, [:all, :public, :private]),
         {:ok, affiliations} <- affiliation_option(opts),
         {:ok, type} <-
           enum_option(opts, :type, :all, [:all, :owner, :public, :private, :member]),
         :ok <- validate_type_filter_conflicts(opts),
         {:ok, sort} <-
           enum_option(opts, :sort, :full_name, [:created, :updated, :pushed, :full_name]),
         {:ok, direction} <- direction_option(opts, sort),
         {:ok, since} <- datetime_option(opts, :since),
         {:ok, before} <- datetime_option(opts, :before) do
      {:ok,
       %{
         page: page,
         per_page: per_page,
         visibility_ceiling: visibility_ceiling,
         visibility: visibility,
         affiliations: affiliations,
         type: type,
         sort: sort,
         direction: direction,
         since: since,
         before: before
       }}
    end
  end

  defp validate_account_list_options(account, actor, opts) do
    default_sort = if match?(%Organization{}, account), do: :created, else: :full_name

    with {:ok, page} <- pagination_option(opts, :page, 1, 1, :infinity),
         {:ok, per_page} <- pagination_option(opts, :per_page, 30, 1, 100),
         {:ok, requested_ceiling} <-
           enum_option(opts, :visibility_ceiling, :all, [:public, :all]),
         {:ok, type} <- account_type_option(account, opts),
         {:ok, sort} <-
           enum_option(opts, :sort, default_sort, [:created, :updated, :pushed, :full_name]),
         {:ok, direction} <- direction_option(opts, sort) do
      visibility_ceiling = if is_nil(actor), do: :public, else: requested_ceiling

      {:ok,
       %{
         page: page,
         per_page: per_page,
         visibility_ceiling: visibility_ceiling,
         type: type,
         sort: sort,
         direction: direction
       }}
    end
  end

  defp account_type_option(%User{}, opts) do
    enum_option(opts, :type, :owner, [:all, :owner, :member])
  end

  defp account_type_option(%Organization{}, opts) do
    enum_option(
      opts,
      :type,
      :all,
      [:all, :public, :private, :forks, :sources, :member, :internal]
    )
  end

  defp pagination_option(opts, field, default, minimum, maximum) do
    value = Keyword.get(opts, field, default)

    if is_integer(value) and value >= minimum and
         (maximum == :infinity or value <= maximum) do
      {:ok, value}
    else
      validation_result(Atom.to_string(field), :invalid)
    end
  end

  defp enum_option(opts, field, default, allowed) do
    value = opts |> Keyword.get(field, default) |> enum_value()

    if value in allowed,
      do: {:ok, value},
      else: validation_result(Atom.to_string(field), :invalid)
  end

  defp enum_value(value) when is_atom(value), do: value

  defp enum_value(value) when is_binary(value) do
    case value do
      "all" -> :all
      "public" -> :public
      "private" -> :private
      "owner" -> :owner
      "member" -> :member
      "created" -> :created
      "updated" -> :updated
      "pushed" -> :pushed
      "full_name" -> :full_name
      "asc" -> :asc
      "desc" -> :desc
      "forks" -> :forks
      "sources" -> :sources
      "internal" -> :internal
      _value -> :invalid
    end
  end

  defp enum_value(_value), do: :invalid

  defp affiliation_option(opts) do
    case Keyword.fetch(opts, :affiliation) do
      :error ->
        {:ok, [:owner, :collaborator, :organization_member]}

      {:ok, value} when is_binary(value) ->
        affiliations = String.split(value, ",", trim: false)
        normalized = Enum.map(affiliations, &affiliation_value/1)

        cond do
          length(affiliations) > 100 ->
            validation_result("affiliation", :unprocessable)

          affiliations != [] and Enum.all?(normalized, &(&1 != :invalid)) and
              Enum.uniq(normalized) == normalized ->
            {:ok, normalized}

          true ->
            validation_result("affiliation", :invalid)
        end

      {:ok, _value} ->
        validation_result("affiliation", :invalid)
    end
  end

  defp affiliation_value("owner"), do: :owner
  defp affiliation_value("collaborator"), do: :collaborator
  defp affiliation_value("organization_member"), do: :organization_member
  defp affiliation_value(_value), do: :invalid

  defp validate_type_filter_conflicts(opts) do
    if Keyword.has_key?(opts, :type) and
         (Keyword.has_key?(opts, :visibility) or Keyword.has_key?(opts, :affiliation)) do
      {:error, {:validation, [validation_error("type", :invalid)]}}
    else
      :ok
    end
  end

  defp direction_option(opts, sort) do
    default = if sort == :full_name, do: :asc, else: :desc
    enum_option(opts, :direction, default, [:asc, :desc])
  end

  defp datetime_option(opts, field) do
    case Keyword.fetch(opts, field) do
      :error ->
        {:ok, nil}

      {:ok, value} when is_binary(value) ->
        case DateTime.from_iso8601(value) do
          {:ok, datetime, _offset} -> {:ok, normalize_datetime_bound(datetime, field)}
          _result -> validation_result(Atom.to_string(field), :invalid)
        end

      {:ok, _value} ->
        validation_result(Atom.to_string(field), :invalid)
    end
  end

  defp normalize_datetime_bound(%DateTime{microsecond: {0, _precision}} = datetime, _field),
    do: DateTime.truncate(datetime, :second)

  defp normalize_datetime_bound(datetime, :before) do
    datetime
    |> DateTime.truncate(:second)
    |> DateTime.add(1, :second)
  end

  defp normalize_datetime_bound(datetime, :since), do: DateTime.truncate(datetime, :second)

  defp accessible_repository_query(actor, params) do
    ids = accessible_repository_ids(actor, params.affiliations)

    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> where([repository, _owner], repository.id in subquery(ids))
    |> apply_visibility_ceiling(params.visibility_ceiling)
    |> apply_accessible_visibility_filter(params.visibility)
    |> apply_accessible_type_filter(actor, params.type)
    |> apply_updated_bound(:since, params.since)
    |> apply_updated_bound(:before, params.before)
  end

  defp accessible_repository_ids(%User{id: actor_id}, affiliations) do
    relationship = affiliation_dynamic(affiliations, actor_id)

    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> join(:left, [repository, _owner], membership in OrganizationMember,
      on:
        membership.organization_id == repository.owner_user_id and membership.user_id == ^actor_id
    )
    |> join(:left, [repository, _owner, _membership], collaborator in Collaborator,
      on: collaborator.repository_id == repository.id and collaborator.user_id == ^actor_id
    )
    |> where(
      [_repository, owner, _membership, _collaborator],
      owner.state == :active
    )
    |> where(^relationship)
    |> select([repository, _owner, _membership, _collaborator], repository.id)
    |> distinct(true)
  end

  defp affiliation_dynamic(affiliations, actor_id) do
    Enum.reduce(affiliations, dynamic(false), fn
      :owner, dynamic_query ->
        dynamic(
          [repository, owner, _membership, _collaborator],
          ^dynamic_query or
            (repository.owner_user_id == ^actor_id and owner.kind == :user)
        )

      :organization_member, dynamic_query ->
        dynamic(
          [_repository, owner, membership, _collaborator],
          ^dynamic_query or (owner.kind == :organization and not is_nil(membership.id))
        )

      :collaborator, dynamic_query ->
        dynamic(
          [_repository, _owner, _membership, collaborator],
          ^dynamic_query or not is_nil(collaborator.id)
        )
    end)
  end

  defp apply_visibility_ceiling(query, :all), do: query

  defp apply_visibility_ceiling(query, :public),
    do: where(query, [repository], repository.visibility == :public)

  defp apply_accessible_visibility_filter(query, :all), do: query

  defp apply_accessible_visibility_filter(query, visibility)
       when visibility in [:public, :private] do
    where(query, [repository], repository.visibility == ^visibility)
  end

  defp apply_accessible_type_filter(query, _actor, :all), do: query

  defp apply_accessible_type_filter(query, %User{id: actor_id}, :owner) do
    where(
      query,
      [repository, owner],
      repository.owner_user_id == ^actor_id and owner.kind == :user
    )
  end

  defp apply_accessible_type_filter(query, _actor, visibility)
       when visibility in [:public, :private] do
    where(query, [repository], repository.visibility == ^visibility)
  end

  defp apply_accessible_type_filter(query, %User{id: actor_id}, :member) do
    member_ids =
      ready_repository()
      |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
      |> join(:inner, [repository, _owner], membership in OrganizationMember,
        on:
          membership.organization_id == repository.owner_user_id and
            membership.user_id == ^actor_id
      )
      |> where(
        [_repository, owner, _membership],
        owner.kind == :organization and owner.state == :active
      )
      |> select([repository, _owner, _membership], repository.id)

    where(query, [repository], repository.id in subquery(member_ids))
  end

  defp apply_updated_bound(query, _field, nil), do: query

  defp apply_updated_bound(query, :since, datetime) do
    where(query, [repository], repository.updated_at > ^datetime)
  end

  defp apply_updated_bound(query, :before, datetime) do
    where(query, [repository], repository.updated_at < ^datetime)
  end

  defp account_repository_query(actor, account, params) do
    candidate_ids = account_repository_ids(account, params.type)
    visible_ids = visible_repository_ids(candidate_ids, actor, params.visibility_ceiling)

    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> where([repository, _owner], repository.id in subquery(visible_ids))
  end

  defp account_repository_ids(%User{id: account_id}, type) do
    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> join(:left, [repository, _owner], membership in OrganizationMember,
      on:
        membership.organization_id == repository.owner_user_id and
          membership.user_id == ^account_id
    )
    |> where(
      [_repository, owner, _membership],
      owner.state == :active
    )
    |> where(^user_account_type_dynamic(type, account_id))
    |> select([repository, _owner, _membership], repository.id)
    |> distinct(true)
  end

  defp account_repository_ids(%Organization{id: organization_id}, type) do
    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> where(
      [repository, owner],
      repository.owner_user_id == ^organization_id and owner.kind == :organization and
        owner.state == :active
    )
    |> apply_organization_account_type(type)
    |> select([repository, _owner], repository.id)
  end

  defp user_account_type_dynamic(:owner, account_id) do
    dynamic(
      [repository, owner, _membership],
      repository.owner_user_id == ^account_id and owner.kind == :user
    )
  end

  defp user_account_type_dynamic(:member, _account_id) do
    dynamic(
      [_repository, owner, membership],
      owner.kind == :organization and not is_nil(membership.id)
    )
  end

  defp user_account_type_dynamic(:all, account_id) do
    dynamic(
      [repository, owner, membership],
      (repository.owner_user_id == ^account_id and owner.kind == :user) or
        (owner.kind == :organization and not is_nil(membership.id))
    )
  end

  defp apply_organization_account_type(query, :all), do: query

  defp apply_organization_account_type(query, :sources),
    do:
      where(
        query,
        [repository],
        repository.id not in subquery(from edge in Fork, select: edge.repository_id)
      )

  defp apply_organization_account_type(query, :forks),
    do:
      where(
        query,
        [repository],
        repository.id in subquery(from edge in Fork, select: edge.repository_id)
      )

  defp apply_organization_account_type(query, type)
       when type in [:internal, :member] do
    where(query, [_repository], false)
  end

  defp apply_organization_account_type(query, visibility)
       when visibility in [:public, :private] do
    where(query, [repository], repository.visibility == ^visibility)
  end

  defp visible_repository_ids(candidate_ids, _actor, :public) do
    ready_repository()
    |> where([repository], repository.id in subquery(candidate_ids))
    |> where([repository], repository.visibility == :public)
    |> select([repository], repository.id)
  end

  defp visible_repository_ids(candidate_ids, nil, :all) do
    visible_repository_ids(candidate_ids, nil, :public)
  end

  defp visible_repository_ids(candidate_ids, %User{role: :admin}, :all) do
    ready_repository()
    |> where([repository], repository.id in subquery(candidate_ids))
    |> select([repository], repository.id)
  end

  defp visible_repository_ids(candidate_ids, %User{id: actor_id}, :all) do
    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> join(:left, [repository, _owner], membership in OrganizationMember,
      on:
        membership.organization_id == repository.owner_user_id and membership.user_id == ^actor_id
    )
    |> join(:left, [repository, _owner, _membership], collaborator in Collaborator,
      on: collaborator.repository_id == repository.id and collaborator.user_id == ^actor_id
    )
    |> where(
      [repository, _owner, _membership, _collaborator],
      repository.id in subquery(candidate_ids)
    )
    |> where(
      [repository, owner, membership, collaborator],
      repository.visibility == :public or
        (repository.owner_user_id == ^actor_id and owner.kind == :user) or
        (owner.kind == :organization and not is_nil(membership.id)) or
        not is_nil(collaborator.id)
    )
    |> select([repository, _owner, _membership, _collaborator], repository.id)
    |> distinct(true)
  end

  defp load_repository_view_page(actor, query, params) do
    total = Repo.aggregate(query, :count, :id)
    offset = (params.page - 1) * params.per_page

    repositories =
      if offset >= total do
        []
      else
        query
        |> order_repository_query(params.sort, params.direction)
        |> offset(^offset)
        |> limit(^params.per_page)
        |> select([repository, _owner], repository)
        |> Repo.all()
      end

    case build_repository_views(actor, repositories) do
      {:ok, entries} ->
        {:ok,
         %Page{
           entries: entries,
           total: total,
           page: params.page,
           per_page: params.per_page
         }}

      {:error, reason} ->
        {:error, reason}
    end
  end

  defp build_repository_views(actor, repositories) do
    contexts =
      repositories
      |> Enum.map(& &1.id)
      |> load_repository_contexts(actor)

    with_repository_reads(repositories, repository_read_deadline(), fn handles ->
      handles = Map.new(handles, &{repository_read_repository(&1).id, &1})

      Enum.reduce_while(repositories, {:ok, []}, fn repository, {:ok, views} ->
        with {:ok, context} <- Map.fetch(contexts, repository.id),
             {:ok, handle} <- Map.fetch(handles, repository.id),
             :ok <- mask_repository_read(actor, context),
             {:ok, view} <-
               build_repository_view_with_handle(actor, context, context.owner, handle) do
          {:cont, {:ok, [view | views]}}
        else
          :error -> {:halt, {:error, :not_found}}
          {:error, reason} -> {:halt, normalize_repository_view_result({:error, reason})}
        end
      end)
      |> case do
        {:ok, views} -> {:ok, Enum.reverse(views)}
        error -> error
      end
    end)
  end

  defp load_repository_contexts([], _actor), do: %{}

  defp load_repository_contexts(repository_ids, actor) do
    actor_id = if actor, do: actor.id, else: -1

    # Include ancestry and permission-filtered counts in the existing page query.
    # Do not open an extra read handle or load all children of a large network.
    counts =
      visible_forks(repository_ids, actor, :all)
      |> group_by([_repo, _owner, edge], edge.parent_id)
      |> select([repo, _owner, edge], %{parent_id: edge.parent_id, total: count(repo.id)})

    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> join(:left, [_repository, owner], organization in Organization,
      on:
        organization.id == owner.id and owner.kind == :organization and
          organization.kind == :organization and organization.state == :active
    )
    |> join(:left, [repository], membership in OrganizationMember,
      on:
        membership.organization_id == repository.owner_user_id and membership.user_id == ^actor_id
    )
    |> join(:left, [repository], collaborator in Collaborator,
      on: collaborator.repository_id == repository.id and collaborator.user_id == ^actor_id
    )
    |> join(:left, [repository], edge in Fork, on: edge.repository_id == repository.id)
    |> join(:left, [repository], counts in subquery(counts),
      on: counts.parent_id == repository.id
    )
    |> where(
      [repository, owner, organization],
      repository.id in ^repository_ids and owner.state == :active and
        (owner.kind == :user or not is_nil(organization.id))
    )
    |> select(
      [repository, owner, organization, membership, collaborator, edge, counts],
      {owner, organization,
       %{
         repository: repository,
         organization_role: membership.role,
         collaborator_role: collaborator.role,
         fork: edge,
         forks_count: coalesce(counts.total, 0)
       }}
    )
    |> Repo.all()
    |> Map.new(fn {user, organization, context} ->
      {context.repository.id, Map.put(context, :owner, organization || user)}
    end)
  end

  defp visible_forks(parent_ids, actor, ceiling) do
    candidates =
      from edge in Fork, where: edge.parent_id in ^parent_ids, select: edge.repository_id

    visible = visible_repository_ids(candidates, actor, ceiling)

    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> join(:inner, [repository], edge in Fork, on: edge.repository_id == repository.id)
    |> where([repository, owner], repository.id in subquery(visible) and owner.state == :active)
  end

  defp order_repository_query(query, :full_name, :asc) do
    order_by(query, [repository, owner],
      asc: owner.username,
      asc: repository.slug,
      asc: repository.id
    )
  end

  defp order_repository_query(query, :full_name, :desc) do
    order_by(query, [repository, owner],
      desc: owner.username,
      desc: repository.slug,
      desc: repository.id
    )
  end

  defp order_repository_query(query, sort, direction) when sort in [:created, :updated] do
    field = if sort == :created, do: :inserted_at, else: :updated_at

    case direction do
      :asc -> order_by(query, [repository], asc: field(repository, ^field), asc: repository.id)
      :desc -> order_by(query, [repository], desc: field(repository, ^field), desc: repository.id)
    end
  end

  defp order_repository_query(query, :pushed, direction) do
    query = order_by(query, [repository], asc: is_nil(repository.last_pushed_at))

    case direction do
      :asc -> order_by(query, [repository], asc: repository.last_pushed_at, asc: repository.id)
      :desc -> order_by(query, [repository], desc: repository.last_pushed_at, desc: repository.id)
    end
  end

  defp owner_reference(%User{id: id, kind: :user}) when is_integer(id),
    do: {:ok, %{id: id, kind: :user}}

  defp owner_reference(%Organization{id: id, kind: :organization}) when is_integer(id),
    do: {:ok, %{id: id, kind: :organization}}

  defp owner_reference(%Organization{}), do: {:error, :not_found}
  defp owner_reference(%User{}), do: {:error, :not_found}
  defp owner_reference(_owner), do: {:error, :not_found}

  defp authorize_repository_create(repo, actor, %{kind: :user, id: owner_id}) do
    with {:ok, active_actor} <- reload_actor(repo, actor.id),
         %User{} = owner <- repo.get_by(User, id: owner_id, kind: :user, state: :active),
         true <- owner.id == active_actor.id do
      {:ok, %{actor: active_actor, owner: owner}}
    else
      nil -> {:error, :not_found}
      false -> {:error, :forbidden}
      {:error, reason} -> {:error, reason}
    end
  end

  defp authorize_repository_create(repo, actor, %{kind: :organization, id: owner_id}) do
    with {:ok, active_actor} <- reload_actor(repo, actor.id),
         %Organization{} = owner <-
           repo.get_by(Organization,
             id: owner_id,
             kind: :organization,
             state: :active
           ) do
      case organization_role_with_repo(repo, active_actor.id, owner.id) do
        _role when active_actor.role == :admin ->
          {:ok, %{actor: active_actor, owner: owner}}

        :owner ->
          {:ok, %{actor: active_actor, owner: owner}}

        _role ->
          {:error, :forbidden}
      end
    else
      nil -> {:error, :not_found}
      {:error, reason} -> {:error, reason}
    end
  end

  defp reload_actor(repo, actor_id) do
    case repo.get_by(User, id: actor_id, kind: :user, state: :active) do
      %User{} = actor -> {:ok, actor}
      nil -> {:error, :forbidden}
    end
  end

  defp organization_role_with_repo(repo, actor_id, organization_id) do
    OrganizationMember
    |> where(
      [membership],
      membership.user_id == ^actor_id and membership.organization_id == ^organization_id
    )
    |> select([membership], membership.role)
    |> repo.one()
  end

  defp authorize_repository_update(repo, actor, repository_id, permission) do
    with {:ok, active_actor} <- reload_actor(repo, actor.id),
         %Repository{} = repository <- active_repository_for_update(repo, repository_id),
         :ok <- map_update_authorization(active_actor, permission, repository) do
      {:ok, repository}
    else
      nil -> {:error, :not_found}
      {:error, reason} -> {:error, reason}
    end
  end

  defp expected_visibility_option(opts) do
    case Keyword.get(opts, :expected_visibility) do
      nil -> {:ok, nil}
      visibility when visibility in [:public, :private] -> {:ok, visibility}
      _invalid -> {:error, {:conflict, "repository changed"}}
    end
  end

  defp guard_repository_visibility(_repo, _repository_id, nil), do: {:ok, :unchecked}

  defp guard_repository_visibility(repo, repository_id, expected_visibility)
       when expected_visibility in [:public, :private] do
    guarded_query =
      ready_repository()
      |> where(
        [repository],
        repository.id == ^repository_id and repository.visibility == ^expected_visibility
      )

    case repo.update_all(guarded_query, set: [visibility: expected_visibility]) do
      {1, _result} -> {:ok, expected_visibility}
      {0, _result} -> {:error, {:conflict, "repository changed"}}
    end
  end

  defp active_repository_for_update(repo, repository_id) do
    ready_repository()
    |> join(:inner, [repository], owner in User, on: owner.id == repository.owner_user_id)
    |> where(
      [repository, owner],
      repository.id == ^repository_id and owner.state == :active and
        owner.kind in [:user, :organization]
    )
    |> select([repository, _owner], repository)
    |> repo.one()
  end

  defp ready_repository(query \\ Repository) do
    where(
      query,
      [repository],
      repository.lifecycle == :ready and is_nil(repository.deleted_at)
    )
  end

  defp map_update_authorization(actor, permission, repository) do
    case Fornacast.Access.authorize(actor, permission, repository) do
      :ok ->
        :ok

      {:error, :unauthorized} ->
        case Fornacast.Access.authorize(actor, :repository_read, repository) do
          :ok -> {:error, :forbidden}
          {:error, :unauthorized} -> {:error, :not_found}
        end
    end
  end

  defp update_permission(attrs) do
    administrative_fields = [:name, :description, :private, :visibility, :default_branch]

    if Enum.any?(administrative_fields, &has_attr?(attrs, &1)),
      do: :repository_admin,
      else: :repository_write
  end

  defp normalize_api_create(attrs) do
    with {:ok, name} <- required_string_attr(attrs, :name),
         {:ok, description} <- optional_string_attr(attrs, :description),
         {:ok, visibility} <- visibility_attr(attrs, :public),
         {:ok, default_branch} <- default_branch_attr(attrs, "main"),
         {:ok, has_issues} <- boolean_attr(attrs, :has_issues, true),
         {:ok, allow_merge_commit} <- boolean_attr(attrs, :allow_merge_commit, true),
         {:ok, auto_init} <- boolean_attr(attrs, :auto_init, false),
         :ok <- validate_unsupported_features(attrs) do
      {:ok,
       %{
         slug: Repository.normalize_slug(name),
         name: String.trim(name),
         description: if(description == :missing, do: nil, else: description),
         visibility: visibility,
         default_branch: default_branch,
         has_issues: has_issues,
         allow_merge_commit: allow_merge_commit,
         auto_init: auto_init
       }}
    end
  end

  defp normalize_api_update(attrs) do
    with {:ok, name} <- optional_string_attr(attrs, :name),
         {:ok, description} <- optional_string_attr(attrs, :description),
         {:ok, visibility} <- visibility_attr(attrs, :missing),
         {:ok, default_branch} <- default_branch_attr(attrs, :missing),
         {:ok, has_issues} <- boolean_attr(attrs, :has_issues, :missing),
         {:ok, allow_merge_commit} <- boolean_attr(attrs, :allow_merge_commit, :missing),
         :ok <- validate_unsupported_features(attrs),
         :ok <- reject_update_auto_init(attrs) do
      params = %{}
      params = put_supplied(params, :description, description)
      params = put_supplied(params, :visibility, visibility)
      params = put_supplied(params, :default_branch, default_branch)
      params = put_supplied(params, :has_issues, has_issues)
      params = put_supplied(params, :allow_merge_commit, allow_merge_commit)

      params =
        case name do
          :missing ->
            params

          value ->
            params
            |> Map.put(:name, String.trim(value))
            |> Map.put(:slug, Repository.normalize_slug(value))
        end

      {:ok, params}
    end
  end

  defp required_string_attr(attrs, field) do
    case fetch_attr(attrs, field) do
      :missing -> validation_result(Atom.to_string(field), :missing_field)
      {:ok, value} -> validate_required_string(field, value)
    end
  end

  defp validate_required_string(field, value) when is_binary(value) do
    if String.trim(value) == "" or contains_nul?(value),
      do: validation_result(Atom.to_string(field), :invalid),
      else: {:ok, value}
  end

  defp validate_required_string(field, _value),
    do: validation_result(Atom.to_string(field), :invalid)

  defp optional_string_attr(attrs, field) do
    case fetch_attr(attrs, field) do
      :missing -> {:ok, :missing}
      {:ok, nil} when field == :description -> {:ok, nil}
      {:ok, value} when is_binary(value) -> validate_optional_string(field, value)
      {:ok, _value} -> validation_result(Atom.to_string(field), :invalid)
    end
  end

  defp validate_optional_string(field, value) do
    cond do
      contains_nul?(value) -> validation_result(Atom.to_string(field), :invalid)
      field == :name and String.trim(value) == "" -> validation_result("name", :invalid)
      true -> {:ok, if(field == :description, do: value, else: String.trim(value))}
    end
  end

  defp default_branch_attr(attrs, default) do
    case fetch_attr(attrs, :default_branch) do
      :missing ->
        {:ok, default}

      {:ok, value} when is_binary(value) ->
        value = String.trim(value)

        if value == "" or contains_nul?(value),
          do: validation_result("default_branch", :invalid),
          else: {:ok, value}

      {:ok, _value} ->
        validation_result("default_branch", :invalid)
    end
  end

  defp visibility_attr(attrs, default) do
    private = fetch_attr(attrs, :private)
    visibility = fetch_attr(attrs, :visibility)

    with {:ok, private_visibility} <- private_visibility(private),
         {:ok, explicit_visibility} <- explicit_visibility(visibility),
         :ok <- validate_visibility_match(private_visibility, explicit_visibility) do
      {:ok, explicit_visibility || private_visibility || default}
    end
  end

  defp private_visibility(:missing), do: {:ok, nil}
  defp private_visibility({:ok, true}), do: {:ok, :private}
  defp private_visibility({:ok, false}), do: {:ok, :public}
  defp private_visibility({:ok, _value}), do: validation_result("private", :invalid)

  defp explicit_visibility(:missing), do: {:ok, nil}
  defp explicit_visibility({:ok, value}) when value in [:public, :private], do: {:ok, value}
  defp explicit_visibility({:ok, "public"}), do: {:ok, :public}
  defp explicit_visibility({:ok, "private"}), do: {:ok, :private}

  defp explicit_visibility({:ok, value}) when value in [:internal, "internal"],
    do: validation_result("visibility", :unprocessable)

  defp explicit_visibility({:ok, value}) when is_binary(value) do
    if contains_nul?(value),
      do: validation_result("visibility", :invalid),
      else: validation_result("visibility", :invalid)
  end

  defp explicit_visibility({:ok, _value}), do: validation_result("visibility", :invalid)

  defp validate_visibility_match(nil, _visibility), do: :ok
  defp validate_visibility_match(_private, nil), do: :ok
  defp validate_visibility_match(visibility, visibility), do: :ok

  defp validate_visibility_match(_private, _visibility),
    do: {:error, {:validation, [validation_error("visibility", :invalid)]}}

  defp boolean_attr(attrs, field, default) do
    case fetch_attr(attrs, field) do
      :missing -> {:ok, default}
      {:ok, value} when is_boolean(value) -> {:ok, value}
      {:ok, _value} -> validation_result(Atom.to_string(field), :invalid)
    end
  end

  defp validate_unsupported_features(attrs) do
    errors =
      Enum.flat_map(@unsupported_features, fn field ->
        case fetch_attr(attrs, field) do
          :missing -> []
          {:ok, false} -> []
          {:ok, true} -> [validation_error(Atom.to_string(field), :unprocessable)]
          {:ok, _value} -> [validation_error(Atom.to_string(field), :invalid)]
        end
      end)

    if errors == [], do: :ok, else: {:error, {:validation, errors}}
  end

  defp reject_update_auto_init(attrs) do
    case fetch_attr(attrs, :auto_init) do
      :missing -> :ok
      {:ok, _value} -> {:error, {:validation, [validation_error("auto_init", :unprocessable)]}}
    end
  end

  defp put_supplied(map, _field, :missing), do: map
  defp put_supplied(map, field, value), do: Map.put(map, field, value)

  defp fetch_attr(attrs, field) do
    string_field = Atom.to_string(field)

    cond do
      Map.has_key?(attrs, string_field) -> {:ok, Map.fetch!(attrs, string_field)}
      Map.has_key?(attrs, field) -> {:ok, Map.fetch!(attrs, field)}
      true -> :missing
    end
  end

  defp has_attr?(attrs, field), do: fetch_attr(attrs, field) != :missing

  defp validate_repository_update(repository, params) do
    changeset = Repository.api_update_changeset(repository, params)

    cond do
      not changeset.valid? ->
        {:error, {:validation, repository_changeset_errors(changeset)}}

      Changeset.get_change(changeset, :visibility) != nil and Repo.get(Fork, repository.id) != nil ->
        validation_result("visibility", :invalid)

      branch = Changeset.get_change(changeset, :default_branch) ->
        validate_changed_default_branch(repository, branch, changeset)

      true ->
        {:ok, changeset}
    end
  end

  defp validate_changed_default_branch(repository, branch, changeset) do
    selector = %GitCore.RefSelector{kind: :branch, full_name: "refs/heads/#{branch}"}

    with_repository_read(repository, repository_read_deadline(), fn handle ->
      case GitCore.resolve_snapshot(repository_read_path(handle), selector) do
        {:ok, %GitCore.Snapshot{}} ->
          {:ok, changeset}

        {:error, %GitCore.Error{kind: kind}} when kind in [:empty_repository, :ref_not_found] ->
          validation_result("default_branch", :missing)

        {:error, %GitCore.Error{kind: kind}} ->
          {:error, {:unavailable, kind}}
      end
    end)
    |> case do
      {:error, reason} when reason in [:storage_unavailable, :unavailable] ->
        {:error, {:unavailable, :storage_unavailable}}

      {:error, :deadline_exceeded} ->
        {:error, {:unavailable, :read_timeout}}

      result ->
        result
    end
  end

  defp repository_read_deadline do
    System.monotonic_time(:millisecond) + GitCore.Limits.get(:content_deadline_ms)
  end

  defp map_create_api_result({:ok, %{repository: repository}}, _storage_path),
    do: {:ok, repository}

  defp map_create_api_result(
         {:error, :authorization, reason, _changes},
         _storage_path
       ) do
    {:error, reason}
  end

  defp map_create_api_result(
         {:error, :repository, %Changeset{} = changeset, _changes},
         _storage_path
       ) do
    {:error, {:validation, repository_changeset_errors(changeset)}}
  end

  defp map_create_api_result({:error, :storage, reason, _changes}, storage_path) do
    cleanup_generated_storage(storage_path)
    {:error, {:unavailable, dependency_error_kind(reason)}}
  end

  defp map_create_api_result(
         {:error, :audit, %Changeset{}, _changes},
         storage_path
       ) do
    cleanup_generated_storage(storage_path)
    validation_result("base", :unprocessable)
  end

  defp map_create_api_result({:error, _step, _reason, _changes}, storage_path) do
    cleanup_generated_storage(storage_path)
    validation_result("base", :unprocessable)
  end

  defp map_update_api_result({:ok, %{repository: repository}}), do: {:ok, repository}

  defp map_update_api_result({:error, :visibility_guard, reason, _changes}),
    do: {:error, reason}

  defp map_update_api_result({:error, :authorization, reason, _changes}),
    do: {:error, reason}

  defp map_update_api_result({:error, :validation, reason, _changes}),
    do: {:error, reason}

  defp map_update_api_result({:error, :repository, %Changeset{} = changeset, _changes}) do
    {:error, {:validation, repository_changeset_errors(changeset)}}
  end

  defp map_update_api_result({:error, :audit, %Changeset{}, _changes}),
    do: validation_result("base", :unprocessable)

  defp map_update_api_result({:error, _step, _reason, _changes}),
    do: validation_result("base", :unprocessable)

  defp repository_changeset_errors(%Changeset{} = changeset) do
    changeset.errors
    |> Enum.map(fn {field, {_message, metadata}} ->
      code = if Keyword.get(metadata, :constraint) == :unique, do: :already_exists, else: :invalid
      validation_error(repository_error_field(field), code)
    end)
    |> Enum.uniq()
  end

  defp repository_error_field(:slug), do: "name"
  defp repository_error_field(:owner_user_id), do: "name"
  defp repository_error_field(field), do: Atom.to_string(field)

  defp validation_result(field, code) do
    {:error, {:validation, [validation_error(field, code)]}}
  end

  defp validation_error(field, code) do
    %{resource: "Repository", field: field, code: code}
  end

  defp dependency_error_kind(%GitCore.Error{kind: kind}), do: kind

  defp dependency_error_kind({kind, _detail}) when is_atom(kind),
    do: safe_dependency_kind(kind)

  defp dependency_error_kind({kind, _detail}) when is_binary(kind), do: safe_dependency_atom(kind)
  defp dependency_error_kind(kind) when is_atom(kind), do: safe_dependency_kind(kind)
  defp dependency_error_kind(_reason), do: :storage_unavailable

  defp safe_dependency_kind(kind)
       when kind in [:storage_unavailable, :invalid_repository, :scan_timeout, :scan_busy],
       do: kind

  defp safe_dependency_kind(_kind), do: :storage_unavailable

  defp safe_dependency_atom("storage_unavailable"), do: :storage_unavailable
  defp safe_dependency_atom("invalid_repository"), do: :invalid_repository
  defp safe_dependency_atom("scan_timeout"), do: :scan_timeout
  defp safe_dependency_atom(_kind), do: :storage_unavailable

  defp cleanup_generated_storage(storage_path) do
    storage_path
    |> Storage.repository_path!()
    |> File.rm_rf()

    :ok
  rescue
    File.Error -> :ok
  end

  defp safe_request_metadata(metadata) do
    [:request_id, :api_version, :ip_address, :user_agent, :token_id]
    |> Enum.reduce(%{}, fn field, safe ->
      case fetch_attr(metadata, field) do
        :missing -> safe
        {:ok, value} -> Map.put(safe, field, value)
      end
    end)
  end

  defp contains_nul?(value) when is_binary(value),
    do: :binary.match(value, <<0>>) != :nomatch

  defp normalize_create_attrs(attrs) do
    slug =
      attrs
      |> get_attr(:slug)
      |> case do
        nil -> get_attr(attrs, :name)
        value -> value
      end
      |> Repository.normalize_slug()

    %{
      name: get_attr(attrs, :name) || slug,
      slug: slug,
      description: get_attr(attrs, :description),
      visibility: get_attr(attrs, :visibility) || :private,
      default_branch: get_attr(attrs, :default_branch) || "main"
    }
  end

  defp get_attr(attrs, key) do
    Map.get(attrs, key) || Map.get(attrs, Atom.to_string(key))
  end

  defp owner_account_id!(%User{kind: kind, id: id}) when kind in [:user, :organization], do: id
  defp owner_account_id!(%Organization{id: id}), do: id

  defp ssh_username(_owner, %User{kind: :user} = actor), do: actor.username
  defp ssh_username(%User{} = owner, _actor), do: owner.username
  defp ssh_username(%Organization{} = owner, _actor), do: owner.username

  defp generate_storage_path(owner_user_id, slug) do
    nonce = :crypto.strong_rand_bytes(24)

    digest =
      :sha256
      |> :crypto.hash("#{owner_user_id}:#{slug}:#{Base.url_encode64(nonce, padding: false)}")
      |> Base.encode16(case: :lower)

    Path.join([
      "@hashed",
      String.slice(digest, 0, 2),
      String.slice(digest, 2, 2),
      digest <> ".git"
    ])
  end

  defp import_shadow_slug(item_id) do
    suffix =
      12
      |> :crypto.strong_rand_bytes()
      |> Base.encode16(case: :lower)

    "import-#{item_id}-#{suffix}"
  end

  defp positive_integer(value) when is_integer(value) and value > 0, do: {:ok, value}
  defp positive_integer(_value), do: :error

  defp init_repository_storage(%Repository{} = repository) do
    path = absolute_storage_path(repository)

    with :ok <- File.mkdir_p(Path.dirname(path)),
         {:ok, _path} <- GitCore.init_bare(path, repository.default_branch) do
      {:ok, path}
    else
      {:error, reason} -> {:error, reason}
    end
  rescue
    File.Error -> {:error, :storage_unavailable}
  end

  defp cleanup_storage(repository, reason) do
    repository
    |> absolute_storage_path()
    |> File.rm_rf()

    {:error, reason}
  end

  defp valid_git_path_segment?(segment) do
    String.downcase(segment) == Repository.normalize_slug(segment) and segment != ""
  end
end
