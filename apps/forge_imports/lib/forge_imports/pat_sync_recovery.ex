defmodule ForgeImports.PatSyncRecovery do
  @moduledoc false
  import Ecto.Query
  alias ForgeImports.{ImportRun, PatSyncRun, RepositoryItem}
  alias Fornacast.Repo

  # Called while holding the configuration lock. Reconstruct the previous decision
  # from durable lineage so node restarts cannot starve inventory discovery.
  def next(job) do
    previous_parent =
      Repo.one(
        from(previous in PatSyncRun,
          left_join: run in ImportRun,
          on: run.id == previous.import_run_id,
          where: previous.configuration_id == ^job.configuration_id and previous.id < ^job.id,
          order_by: [desc: previous.id],
          limit: 1,
          select: run.predecessor_run_id
        )
      )

    if is_nil(previous_parent) do
      # Oldest first lets independent chains take turns when several repos fail.
      Repo.one(from([previous, _, _] in candidates(job), order_by: previous.id, limit: 1))
    end
  end

  # A forced restart may only take over the task the operator requested.
  def restarting(job, previous) do
    Repo.one(from([p, _, _] in candidates(job), where: p.id == ^previous.id, limit: 1))
  end

  # A fresh discovery must not start a second import over recoverable staging.
  # Keep the failed repository visible and let the next recovery adopt its work.
  def reserved_ids(job) do
    Repo.all(from([_, _, item] in candidates(job), select: item.github_repository_id))
    |> MapSet.new()
  end

  defp candidates(job) do
    query =
      from(previous in PatSyncRun,
        join: run in ImportRun,
        on: run.id == previous.import_run_id,
        join: item in RepositoryItem,
        on: item.import_run_id == run.id,
        left_join: successor in ImportRun,
        on: successor.predecessor_run_id == run.id,
        where:
          previous.configuration_id == ^job.configuration_id and previous.id < ^job.id and
            previous.state == "failed" and previous.credential_source == ^job.credential_source and
            previous.github_organization == ^job.github_organization and
            is_nil(successor.id) and run.state in [:failed, :canceled, :completed_with_warnings] and
            item.selected == true and item.state in [:failed, :canceled] and
            is_nil(item.cleanup_state) and item.publication_evidence == ^%{}
      )

    case job.credential_source do
      :personal ->
        where(
          query,
          [previous, run],
          previous.owner_user_id == ^job.owner_user_id and
            previous.github_identity_id == ^job.github_identity_id and
            run.credential_source == :saved
        )

      :public ->
        where(
          query,
          [previous, run],
          previous.public_configuration_version == ^job.public_configuration_version and
            run.credential_source == :public
        )

      :organization_device ->
        where(
          query,
          [previous, run],
          previous.organization_connection_id == ^job.organization_connection_id and
            previous.organization_connection_version == ^job.organization_connection_version and
            previous.organization_credential_id == ^job.organization_credential_id and
            previous.organization_credential_version == ^job.organization_credential_version and
            previous.github_installation_id == ^job.github_installation_id and
            run.credential_source == :organization_device
        )
    end
  end
end
