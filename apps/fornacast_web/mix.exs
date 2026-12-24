defmodule FornacastWeb.MixProject do
  use Mix.Project

  def project do
    [
      app: :fornacast_web,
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
      extra_applications: [:logger],
      mod: {FornacastWeb.Application, []}
    ]
  end

  # Run "mix help deps" to learn about dependencies.
  defp deps do
    [
      {:fornacast, in_umbrella: true},
      {:fornacast_component, in_umbrella: true},
      {:forge_accounts, in_umbrella: true},
      {:forge_github, in_umbrella: true},
      {:forge_imports, in_umbrella: true},
      {:forge_issues, in_umbrella: true},
      {:forge_pulls, in_umbrella: true},
      {:forge_releases, in_umbrella: true},
      {:forge_repos, in_umbrella: true},
      {:git_core, in_umbrella: true},
      {:git_lfs, in_umbrella: true},
      {:git_transport, in_umbrella: true},
      {:phoenix, "~> 1.8"},
      {:phoenix_session_process, "~> 1.0"},
      {:duskmoon_phoenix, "~> 2.8"},
      {:duskmoon_icons, "~> 2.8"},
      {:duskmoon_bundler_runtime, "~> 10.1"},
      # TODO(upstream): duskmoon-dev/duskmoon-bundler#61 — verify OXC retries refresh expired download URLs.
      {:duskmoon_bundler, "~> 10.1", runtime: Mix.env() == :dev},
      {:phoenix_ecto, "~> 4.7"},
      {:phoenix_html, "~> 4.4"},
      {:gaoxy_http, "~> 0.16"},
      {:websock_adapter, "~> 0.16", hex: :gaoxy_websock_adapter, override: true},
      {:formata, "~> 0.4"},
      {:mdex, "~> 0.16"},
      {:mdex_native, "~> 0.5"}
    ]
  end
end
