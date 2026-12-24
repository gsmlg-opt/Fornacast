## UI Library

This project uses DuskMoon Web 2.8. Declare its Hex dependencies as `~> 2.8` and keep the resolved Hex and npm versions on the same stable release.

- **`duskmoon_phoenix`** - Phoenix components on Hex and native CSS and JavaScript on npm
- **`duskmoon_icons`** - original DuskMoon icons on Hex
- **`@duskmoon-dev/core`** - Core Tailwind CSS plugin and utilities
- **`@duskmoon-dev/el-alert`** - custom element used by `dm_alert`

Use `DuskmoonPhoenix.Component` and project compositions from `fornacast_component` for the web UI. Do NOT use DaisyUI, other CSS component libraries, or `core_components.ex`.
Use `@duskmoon-dev/core/plugin` as the Tailwind CSS plugin.

Use only original `ui:*` IDs from `Duskmoon.Icons`. Render them with `dm_icon/1` in HEEx or `svg_string/2` in HTML strings. Check names with `Duskmoon.Icons.resolve/2`. Request missing artwork in [DuskMoon Design](https://github.com/duskmoon-dev/design/issues) with the `internal request` label. Do not use third-party icon providers.

### Reporting issues or feature requests

Report Phoenix component, Core, and Elements issues in the consolidated repository with the label `internal request`. [DuskMoon Web issues](https://github.com/duskmoon-dev/duskmoon-web/issues)
