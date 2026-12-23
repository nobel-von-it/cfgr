# cfgr

Declarative dotfiles manager for Linux.

`cfgr` scans a root directory for recipe directories. A recipe directory is detected only when it contains `.recipe.toml`.

## Layout

```text
dotfiles/
  cfgr.toml
  niri/
    .recipe.toml
    config.kdl
  nvim/
    .recipe.toml
    init.lua
    lua/
      ...
```

## Recipe (`.recipe.toml`)

Minimal recipe. An empty file links the whole recipe directory to `$XDG_CONFIG_HOME/<recipe-name>`.

```toml
# empty file
```

Example with common fields:

```toml
# Optional target.
# A single name is resolved under the default target directory ($XDG_CONFIG_HOME by default).
# Absolute paths and paths using ~, $VAR, ${VAR} are also supported.
target = "nvim"

depends_on = ["fonts"]

[requires]
binaries = ["nvim", "git"]
paths = ["$XDG_CONFIG_HOME"]

[links]
# Source is relative to the recipe directory.
# Destination supports ~, $VAR, ${VAR}.
"init.lua" = "$XDG_CONFIG_HOME/nvim/init.lua"
"lua" = { dst = "$XDG_CONFIG_HOME/nvim/lua", mode = "symlink" }
"local.lua" = { dst = "$XDG_CONFIG_HOME/nvim/local.lua", mode = "copy" }

[[prehook]]
action = "ensure_dir"
path = "$XDG_STATE_HOME/nvim"

[[posthook]]
action = "git_clone"
repo = "https://github.com/example/plugin.git"
dst = "$XDG_DATA_HOME/nvim/site/pack/plugins/start/plugin"
update = false

[[posthook]]
action = "chmod"
path = "$XDG_CONFIG_HOME/nvim/init.lua"
mode = "644"

[[posthook]]
action = "shell"
cmd = "echo installed"
# cwd defaults to the recipe directory when omitted
# cwd = "$XDG_CONFIG_HOME/nvim"
```

Supported hooks:

- `git_clone`: `repo`, `dst`, `update` (default: `false`)
- `ensure_dir`: `path`
- `chmod`: `path`, `mode` (octal string, for example `"755"`)
- `systemd_enable`: `unit`, `user` (default: `true`)
- `shell`: `cmd`, optional `cwd`

## Global config (`cfgr.toml`)

`cfgr.toml` is optional and is read from the root directory.

```toml
# Optional. Default: $XDG_CONFIG_HOME
default_target_dir = "$XDG_CONFIG_HOME"

[profiles]
base = ["zsh", "git"]
desktop = ["base", "niri", "waybar"]
```

Profiles can include recipes and other profiles.

## Commands

```bash
# List discovered recipes
cfgr --root ./dotfiles list

# Apply recipes
cfgr --root ./dotfiles apply niri nvim

# Dry run (plan only)
cfgr --root ./dotfiles apply niri --dry-run

# Apply a profile
cfgr --root ./dotfiles apply --profile desktop

# Interactive recipe selection (TTY required)
cfgr --root ./dotfiles apply

# Show status of installed entries
cfgr status

# Remove installed recipes
cfgr remove niri
cfgr remove niri --force
```

## Notes

- State file: `$XDG_STATE_HOME/cfgr/state.toml`
- Backups: `$XDG_STATE_HOME/cfgr/backups/`
- `apply` is plan-based. Use `--dry-run` to inspect actions before execution.
- Destination conflicts require interactive resolution (TTY required).
- Recipes with `shell` hooks are marked non-reversible. `remove` requires `--force` for them.
