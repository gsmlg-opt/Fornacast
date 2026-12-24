defmodule Fornacast.Repo.Migration do
  @moduledoc """
  Column helpers for historical migrations that declare PostgreSQL checks
  separately and need the same checks inline on Turso.
  """

  def add_with_check(column, type, options) do
    case Ecto.Migration.repo().__adapter__() do
      Ecto.Adapters.Turso ->
        Ecto.Adapters.Turso.Migration.add_with_check(column, type, options)

      Ecto.Adapters.Postgres ->
        Ecto.Migration.add(column, type, Keyword.delete(options, :check))
    end
  end

  def column_options(options, name, expression) do
    Keyword.put(options, :check, name: name, expr: expression)
  end
end
