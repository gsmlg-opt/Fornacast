defmodule Fornacast.Repo.Migrations.CreatePullReviews do
  use Ecto.Migration

  def change do
    create table(:branch_protections) do
      add(:repository_id, references(:repositories, on_delete: :delete_all), null: false)
      add(:ref, :string, null: false)
      add(:approvals, :integer, null: false)
      timestamps(type: :utc_datetime)
    end

    create(unique_index(:branch_protections, [:repository_id, :ref]))
    create(constraint(:branch_protections, :approval_range, check: "approvals BETWEEN 0 AND 6"))

    create table(:pull_reviews) do
      add(:pull_request_id, references(:pull_requests, on_delete: :delete_all), null: false)
      add(:user_id, references(:users, on_delete: :nilify_all))
      add(:head_sha, :string, null: false)
      add(:base_ref, :string, null: false)
      add(:state, :string, null: false)
      add(:body, :text, null: false)
      timestamps(type: :utc_datetime)
    end

    create(index(:pull_reviews, [:pull_request_id, :id]))
    create(index(:pull_reviews, [:pull_request_id, :head_sha, :user_id, :id]))

    create(
      constraint(:pull_reviews, :decision,
        check: "state IN ('approved','changes_requested','commented')"
      )
    )

    create table(:pull_review_comments) do
      add(:review_id, references(:pull_reviews, on_delete: :delete_all), null: false)
      add(:path, :text, null: false)
      add(:side, :string, null: false)
      add(:line, :integer, null: false)
      add(:body, :text, null: false)
      timestamps(type: :utc_datetime)
    end

    create(index(:pull_review_comments, [:review_id, :id]))

    create(
      constraint(:pull_review_comments, :anchor, check: "line > 0 AND side IN ('LEFT','RIGHT')")
    )
  end
end
