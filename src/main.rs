mod cli;
mod discovery;
mod env;
mod executor;
mod hooks;
mod model;
mod planner;
mod state;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command};
use discovery::discover_recipes;
use env::{SystemEnv, default_target_dir, expand_path};
use executor::{InteractiveResolver, execute_plan, mark_recipe_reversibility, remove_recipes};
use model::{GlobalConfig, Recipe};
use planner::{Action, build_plan, expand_profile};
use state::{EntryStatus, check_status, load_state, save_state_atomic};
use std::collections::{BTreeMap, HashMap};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = match &cli.root {
        Some(p) => p.clone(),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    match cli.command {
        Command::List => cmd_list(&root),
        Command::Apply {
            recipes,
            profile,
            dry_run,
        } => cmd_apply(&root, &recipes, profile.as_deref(), dry_run),
        Command::Remove { recipes, force } => cmd_remove(&recipes, force),
        Command::Status => cmd_status(),
    }
}

fn cmd_list(root: &Path) -> Result<()> {
    let recipes = discover_recipes(root)
        .with_context(|| format!("failed to discover recipes in {}", root.display()))?;
    let env = SystemEnv;
    let default_target =
        default_target_dir(&env).context("failed to resolve default target dir")?;

    // Stable output order
    let mut sorted: BTreeMap<String, _> = BTreeMap::new();
    for (name, entry) in recipes {
        sorted.insert(name, entry);
    }

    if sorted.is_empty() {
        println!("No recipes found in {}", root.display());
        return Ok(());
    }

    for (name, entry) in sorted {
        let target = resolve_recipe_target(&name, &entry.recipe, &default_target, &env)
            .with_context(|| format!("failed to resolve target for recipe '{name}'"))?;
        println!("{name}\t{}", target.display());
        print_recipe_details(&entry.recipe);
    }

    Ok(())
}

fn cmd_apply(root: &Path, recipes: &[String], profile: Option<&str>, dry_run: bool) -> Result<()> {
    let all = discover_recipes(root)
        .with_context(|| format!("failed to discover recipes in {}", root.display()))?;
    let env = SystemEnv;
    let config = load_global_config(root)?;
    let default_target = resolve_default_target_dir(&config, &env)?;
    let state_path = default_state_path(&env)?;
    let mut state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;

    let selected = resolve_selected_recipes(recipes, profile, &config, &all, &state)?;

    if selected.is_empty() {
        anyhow::bail!("no recipes selected");
    }

    let plan = build_plan(&selected, root, &default_target, &all, &state, &env)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    if dry_run {
        print_plan(&plan);
        return Ok(());
    }

    print_plan(&plan);
    // Mark reversibility up front based on recipe hooks (shell => not reversible).
    // Include dependencies that may appear in the plan.
    let mut seen = std::collections::HashSet::new();
    for action in &plan {
        let name = match action {
            Action::RunPreHook { recipe, .. }
            | Action::RunPostHook { recipe, .. }
            | Action::Symlink { recipe, .. }
            | Action::Copy { recipe, .. }
            | Action::Skip { recipe, .. }
            | Action::Conflict { recipe, .. } => recipe,
        };
        if seen.insert(name.clone())
            && let Some(entry) = all.get(name)
        {
            mark_recipe_reversibility(
                &mut state,
                name,
                crate::hooks::is_recipe_reversible(&entry.recipe),
            );
        }
    }
    let backup_root = default_backup_root(&env)?;
    let resolver = InteractiveResolver;
    execute_plan(&plan, &mut state, &backup_root, &resolver)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    save_state_atomic(&state_path, &state)
        .with_context(|| format!("failed to save state to {}", state_path.display()))?;
    println!("Applied successfully.");
    Ok(())
}

fn cmd_status() -> Result<()> {
    let env = SystemEnv;
    let state_path = default_state_path(&env)?;
    let state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;
    let entries = check_status(&state);

    if entries.is_empty() {
        println!("No installed recipes in state.");
        return Ok(());
    }

    for e in entries {
        let status = match e.status {
            EntryStatus::Ok => "ok",
            EntryStatus::Missing => "missing",
            EntryStatus::ModifiedTarget => "modified",
            EntryStatus::BrokenSymlink => "broken-symlink",
        };
        println!("[{}] {} ({status})", e.recipe, e.dst.display());
    }
    Ok(())
}

fn resolve_selected_recipes(
    recipes: &[String],
    profile: Option<&str>,
    config: &GlobalConfig,
    all: &HashMap<String, discovery::RecipeEntry>,
    state: &state::State,
) -> Result<Vec<String>> {
    if let Some(profile_name) = profile {
        if !recipes.is_empty() {
            anyhow::bail!("use either explicit recipes or --profile, not both");
        }
        return expand_profile(profile_name, &config.profiles, all)
            .map_err(|e| anyhow::anyhow!(e.to_string()));
    }

    if !recipes.is_empty() {
        return Ok(recipes.to_vec());
    }

    // Interactive selection when no args/profile.
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("no recipes specified and no TTY available for interactive selection");
    }

    let mut names: Vec<String> = all.keys().cloned().collect();
    names.sort();
    if names.is_empty() {
        anyhow::bail!("no recipes found");
    }

    let mut options = Vec::new();
    let mut preselected = Vec::new();
    for (idx, name) in names.iter().enumerate() {
        let installed = state.installed.contains_key(name);
        let label = if installed {
            format!("{name} [installed]")
        } else {
            name.clone()
        };
        if installed {
            preselected.push(idx);
        }
        options.push(label);
    }

    let selected_labels = inquirers::widgets::MultiSelect::new("Select recipes to apply", options)
        .selected_indices(preselected)
        .prompt()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let mut selected = Vec::new();
    for label in selected_labels {
        let name = label
            .strip_suffix(" [installed]")
            .unwrap_or(&label)
            .to_string();
        selected.push(name);
    }
    Ok(selected)
}

fn load_global_config(root: &Path) -> Result<GlobalConfig> {
    let path = root.join("cfgr.toml");
    if !path.exists() {
        return Ok(GlobalConfig::default());
    }
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read config {}", path.display()))?;
    let cfg: GlobalConfig = toml::from_str(&content)
        .with_context(|| format!("failed to parse config {}", path.display()))?;
    Ok(cfg)
}

fn resolve_default_target_dir(config: &GlobalConfig, env: &SystemEnv) -> Result<PathBuf> {
    if let Some(raw) = &config.default_target_dir {
        return expand_path(raw, env).context("failed to expand default_target_dir from cfgr.toml");
    }
    default_target_dir(env).context("failed to resolve default target dir")
}

fn cmd_remove(recipes: &[String], force: bool) -> Result<()> {
    let env = SystemEnv;
    let state_path = default_state_path(&env)?;
    let mut state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;

    remove_recipes(recipes, &mut state, force).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    save_state_atomic(&state_path, &state)
        .with_context(|| format!("failed to save state to {}", state_path.display()))?;
    println!("Removed successfully.");
    Ok(())
}

fn default_state_path(env: &SystemEnv) -> Result<PathBuf> {
    let base = env::expand_path("$XDG_STATE_HOME/cfgr", env)
        .context("failed to resolve XDG_STATE_HOME for state path")?;
    Ok(base.join("state.toml"))
}

fn default_backup_root(env: &SystemEnv) -> Result<PathBuf> {
    env::expand_path("$XDG_STATE_HOME/cfgr/backups", env)
        .context("failed to resolve XDG_STATE_HOME for backup path")
}

fn print_plan(plan: &[Action]) {
    if plan.is_empty() {
        println!("Nothing to do.");
        return;
    }
    for action in plan {
        match action {
            Action::RunPreHook { recipe, hook } => {
                println!("[{recipe}] prehook: {}", format_hook(hook));
            }
            Action::Symlink { recipe, src, dst } => {
                println!("[{recipe}] symlink {} -> {}", src.display(), dst.display());
            }
            Action::Copy { recipe, src, dst } => {
                println!("[{recipe}] copy {} -> {}", src.display(), dst.display());
            }
            Action::Skip {
                recipe,
                dst,
                reason,
            } => {
                println!("[{recipe}] skip {} ({reason})", dst.display());
            }
            Action::Conflict {
                recipe,
                src,
                dst,
                mode,
                kind,
            } => {
                let mode = match mode {
                    crate::model::LinkMode::Symlink => "symlink",
                    crate::model::LinkMode::Copy => "copy",
                };
                println!(
                    "[{recipe}] conflict ({mode}) {} -> {} [{}]",
                    src.display(),
                    dst.display(),
                    format_conflict(kind)
                );
            }
            Action::RunPostHook { recipe, hook } => {
                println!("[{recipe}] posthook: {}", format_hook(hook));
            }
        }
    }
}

fn format_hook(hook: &planner::ResolvedHook) -> String {
    match hook {
        planner::ResolvedHook::GitClone { repo, dst, update } => {
            format!(
                "git_clone repo={repo} dst={} update={update}",
                dst.display()
            )
        }
        planner::ResolvedHook::EnsureDir { path } => format!("ensure_dir {}", path.display()),
        planner::ResolvedHook::Chmod { path, mode } => {
            format!("chmod {} {mode}", path.display())
        }
        planner::ResolvedHook::SystemdEnable { unit, user } => {
            format!("systemd_enable unit={unit} user={user}")
        }
        planner::ResolvedHook::Shell { cmd, cwd } => {
            format!("shell cmd={cmd:?} cwd={}", cwd.display())
        }
    }
}

fn format_conflict(kind: &planner::ConflictKind) -> String {
    match kind {
        planner::ConflictKind::OwnedByOtherRecipe(name) => format!("owned by other recipe: {name}"),
        planner::ConflictKind::ForeignSymlink(p) => format!("foreign symlink -> {}", p.display()),
        planner::ConflictKind::RealFileOrDir => "real file or dir".to_string(),
        planner::ConflictKind::BrokenSymlink(p) => format!("broken symlink -> {}", p.display()),
    }
}

fn resolve_recipe_target(
    name: &str,
    recipe: &Recipe,
    default_target: &Path,
    env: &SystemEnv,
) -> Result<PathBuf> {
    match &recipe.target {
        Some(t) => {
            if is_plain_single_component_target(t) {
                Ok(default_target.join(t))
            } else {
                expand_path(t, env).with_context(|| format!("invalid target '{t}'"))
            }
        }
        None => Ok(default_target.join(name)),
    }
}

fn is_plain_single_component_target(target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    if std::path::Path::new(target).is_absolute() {
        return false;
    }
    if target.starts_with('~') || target.starts_with('$') {
        return false;
    }
    if target.contains('/') || target.contains('\\') {
        return false;
    }
    if target == "." || target == ".." {
        return false;
    }
    true
}

fn print_recipe_details(recipe: &Recipe) {
    if !recipe.depends_on.is_empty() {
        println!("  depends_on: {}", recipe.depends_on.join(", "));
    }
    if !recipe.requires.binaries.is_empty() {
        println!(
            "  requires.binaries: {}",
            recipe.requires.binaries.join(", ")
        );
    }
    if !recipe.requires.paths.is_empty() {
        println!("  requires.paths: {}", recipe.requires.paths.join(", "));
    }
    if !recipe.links.is_empty() {
        let mut links: Vec<_> = recipe.links.iter().collect();
        links.sort_by(|a, b| a.0.cmp(b.0));
        for (src, spec) in links {
            let mode = match spec.mode() {
                crate::model::LinkMode::Symlink => "symlink",
                crate::model::LinkMode::Copy => "copy",
            };
            println!("  link: {} -> {} ({mode})", src, spec.dst());
        }
    }
}
