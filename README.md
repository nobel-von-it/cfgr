# cfgr

Declarative dotfiles manager for Linux.

`cfgr` scans a root directory for recipe directories. A recipe directory is detected only when it contains `.recipe.toml`.

## Layout

```text
dotfiles/
  profiles/
    base.toml
    desktop.toml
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

[deps]
packages = ["neovim", "git"]
recipes = ["fonts"]
files = ["$XDG_CONFIG_HOME"]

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

## Profiles (`profiles/<name>.toml`)

Profiles live in `profiles/`; each `<name>.toml` defines `extends`, `recipes`, `packages`, and optional `exclude_recipes` / `exclude_packages`.

```toml
# profiles/base.toml
recipes = ["zsh", "git"]
packages = ["git", "zsh"]
```

```toml
# profiles/desktop.toml
extends = ["base"]
recipes = ["niri", "waybar"]
packages = ["niri", "waybar"]
exclude_packages = ["firefox"]
```

`extends` is expanded with cycle detection. Missing profiles or recipes fail on `Plan`. Excluding a hard dependency declared in `[deps]` of an active recipe fails on `Plan`; unknown exclusion names emit `[WARN]`.

## Packages

Packages declared in recipes and in the active profile are collected into one deduplicated list. Entries can be plain system names or inline tables:

```toml
packages = [
  "ripgrep",
  { name = "rustup", setup = ["rustup default stable"] },
  { name = "herdr", cargo = "https://github.com/example/herdr" },
  { name = "mytool", git = "https://github.com/example/mytool", build = "make", bin = "mytool" },
]
```

System packages are installed first in one batch using `paru`, `yay`, or `pacman` (auto-detected in that order), or the manager set in `CFGR_PKG_MANAGER`; `setup` commands then run once per package, followed by `cargo install --git` and git clone/build packages in deterministic order. Conflicting specs with the same `name` fail on `Plan`. Non-system packages are skipped when their target binary is already present.

Run `cfgr` as a normal user; the package manager handles privilege escalation with inherited stdin/stdout/stderr. Never run `sudo cfgr`.

`state.toml` tracks `owned = true` only for packages installed by `cfgr`, their source (`system`, `cargo`, or `git`), `setup_done`, and a reference count per package. `cfgr doctor` compares only system packages, and `--purge-packages` skips cargo/git packages with a warning.

## Notation and exclusions

`cfgr tree` and plan logs use typed prefixes: `@name` for profiles, `cfg:name` for recipes, `pkg:name` for packages, and `file:path` for `[deps].files` checks.

`-x` / `--exclude` is repeatable on `apply` and `tree`:

- `-x mako` excludes both `cfg:mako` and `pkg:mako`
- `-x cfg:mako` excludes only the recipe
- `-x pkg:mako` excludes only the package

## Commands

```bash
# Generate a .recipe.toml template in the current config directory
cd dotfiles/niri && cfgr init

# Generate a profile template
cfgr --root ./dotfiles init --profile desktop
# (use --force to overwrite an existing template)

# List discovered recipes
cfgr --root ./dotfiles list

# Show profile dependency tree (read-only)
cfgr --root ./dotfiles tree desktop

# Apply recipes
cfgr --root ./dotfiles apply niri nvim

# Dry run (plan only)
cfgr --root ./dotfiles apply niri --dry-run

# Apply a profile (tree is shown for confirmation unless --yes)
cfgr --root ./dotfiles apply --profile desktop
cfgr --root ./dotfiles apply --profile desktop --yes
cfgr --root ./dotfiles apply --profile desktop -x pkg:firefox

# Interactive recipe selection (TTY required)
cfgr --root ./dotfiles apply

# Show status of installed entries
cfgr status

# Show explicitly installed system packages not declared in profiles/recipes
cfgr doctor

# Remove installed recipes (system packages are never removed)
cfgr remove niri
cfgr remove niri --force

# Also remove cfgr-owned packages with zero references
cfgr remove niri --purge-packages
```

## Notes

- State file: `$XDG_STATE_HOME/cfgr/state.toml`
- Backups: `$XDG_STATE_HOME/cfgr/backups/`
- `apply` is plan-based. Use `--dry-run` to inspect actions before execution.
- Destination conflicts require interactive resolution (TTY required).
- Recipes with `shell` hooks are marked non-reversible. `remove` requires `--force` for them.
- `--purge-packages` removes a package only when its reference count in `state.toml` is zero and `owned = true`.
