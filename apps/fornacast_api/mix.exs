defmodule FornacastAPI.MixProject do
  use Mix.Project

  def project do
    [
      app: :fornacast_api,
      version: "0.10.0",
      build_path: "../../_build",
      config_path: "../../config/config.exs",
      deps_path: "../../deps",
      lockfile: "../../mix.lock",
      elixir: "~> 1.18",
      start_permanent: Mix.env() == :prod,
      elixirc_paths: elixirc_paths(Mix.env()),
      deps: deps()
    ]
  end

  def application do
    [
      extra_applications: [:logger],
      mod: {FornacastAPI.Application, []}
    ]
  end

  defp elixirc_paths(:test), do: ["lib", "test/support"]
  defp elixirc_paths(_env), do: ["lib"]

  defp deps do
    [
      {:fornacast, in_umbrella: true},
      {:forge_accounts, in_umbrella: true},
      {:forge_repos, in_umbrella: true},
      {:forge_issues, in_umbrella: true},
      {:forge_pulls, in_umbrella: true},
      {:forge_releases, in_umbrella: true},
      {:forge_github, in_umbrella: true},
      {:forge_mirrors, in_umbrella: true},
      {:git_core, in_umbrella: true},
      {:phoenix, "~> 1.8"},
      {:gaoxy_http, "~> 0.16"},
      {:websock_adapter, "~> 0.16", hex: :gaoxy_websock_adapter, override: true},
      {:absinthe, "~> 1.14"},
      {:absinthe_plug, "~> 1.6"},
      {:formata, "~> 0.4"},
      {:open_api_spex, "~> 3.22", only: :test, runtime: false}
    ]
  end
end
