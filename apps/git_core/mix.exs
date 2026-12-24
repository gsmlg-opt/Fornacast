defmodule GitCore.MixProject do
  use Mix.Project

  def project do
    [
      app: :git_core,
      version: "0.10.0",
      build_path: "../../_build",
      config_path: "../../config/config.exs",
      deps_path: "../../deps",
      lockfile: "../../mix.lock",
      elixir: "~> 1.18",
      start_permanent: Mix.env() == :prod,
      deps: deps()
    ]
  end

  # Run "mix help compile.app" to learn about applications.
  def application do
    [
      extra_applications: [:logger, :erlexec],
      mod: {GitCore.Application, []}
    ]
  end

  # Run "mix help deps" to learn about dependencies.
  defp deps do
    [
      # Link exec-port against the libc used by the build host and release runtime.
      {:erlexec, "~> 2.7", system_env: [{"REBUILD_ERLEXEC", "1"}]},
      {:rustler, "~> 0.38"}
    ]
  end
end
