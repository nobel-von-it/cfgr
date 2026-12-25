mod cli;
mod discovery;
mod env;
mod executor;
mod hooks;
mod init;
mod model;
mod pkg;
mod planner;
mod state;
mod tree;

use anyhow::{Context, Result};
use clap::Parser;
use cli::{Cli, Command};
use discovery::{discover_recipes, load_profiles};
use env::{SystemEnv, default_target_dir, expand_path};
use executor::{
    InteractiveResolver, execute_plan_with_packages, mark_recipe_reversibility,
    remove_recipes_with_packages,
};
use model::{Profile, Recipe};
use planner::{
    Action, Exclusions, build_plan_with_state, expand_profile_with_exclusions, resolve_order,
};
use state::{EntryStatus, State, check_status, load_state, save_state_atomic};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tree::{build_profile_tree, build_selection_tree, render_tree};

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = match &cli.root {
        Some(p) => p.clone(),
        None => std::env::current_dir().context("failed to determine current directory")?,
    };

    match cli.command {
        Command::Init { profile, force } => cmd_init(&root, profile.as_deref(), force),
        Command::List => cmd_list(&root),
        Command::Apply {
            recipes,
            profile,
            dry_run,
            exclude,
            yes,
        } => cmd_apply(
            &root,
            &recipes,
            profile.as_deref(),
            dry_run,
            &Exclusions::from_cli(&exclude),
            yes,
        ),
        Command::Tree { profile, exclude } => {
            cmd_tree(&root, &profile, &Exclusions::from_cli(&exclude))
        }
        Command::Remove {
            recipes,
            force,
            purge_packages,
        } => cmd_remove(&recipes, force, purge_packages),
        Command::Status => cmd_status(),
        Command::Doctor => cmd_doctor(&root),
    }
}

fn cmd_init(root: &Path, profile: Option<&str>, force: bool) -> Result<()> {
    let path = match profile {
        Some(name) => {
            init::init_profile(root, name, force).map_err(|e| anyhow::anyhow!(e.to_string()))?
        }
        None => init::init_recipe(root, force).map_err(|e| anyhow::anyhow!(e.to_string()))?,
    };
    println!("Created {}", path.display());
    Ok(())
}

fn cmd_tree(root: &Path, profile: &str, exclusions: &Exclusions) -> Result<()> {
    let all = discover_recipes(root)
        .with_context(|| format!("failed to discover recipes in {}", root.display()))?;
    let profiles = load_profiles(root)
        .with_context(|| format!("failed to load profiles in {}", root.display()))?;
    let tree = build_profile_tree(profile, &profiles, &all, exclusions)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    print!("{}", render_tree(&tree.root));
    for warning in &tree.warnings {
        println!("{warning}");
    }
    Ok(())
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

#[allow(clippy::too_many_arguments)]
fn cmd_apply(
    root: &Path,
    recipes: &[String],
    profile: Option<&str>,
    dry_run: bool,
    exclusions: &Exclusions,
    yes: bool,
) -> Result<()> {
    let all = discover_recipes(root)
        .with_context(|| format!("failed to discover recipes in {}", root.display()))?;
    let profiles = load_profiles(root)
        .with_context(|| format!("failed to load profiles in {}", root.display()))?;
    let env = SystemEnv;
    let default_target =
        default_target_dir(&env).context("failed to resolve default target dir")?;
    let state_path = default_state_path(&env)?;
    let mut state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;

    let selection =
        resolve_selected_recipes(recipes, profile, &profiles, &all, &state, exclusions)?;
    let selected = &selection.recipes;
    let profile_packages = &selection.packages;

    if selected.is_empty() && profile_packages.is_empty() {
        anyhow::bail!("no recipes selected");
    }

    let ordered = resolve_order(selected, &all).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let mut declared_specs: Vec<model::PackageSpec> = Vec::new();
    let mut seen_specs: HashSet<String> = HashSet::new();
    for spec in profile_packages.iter().chain(
        ordered
            .iter()
            .flat_map(|name| all[name].recipe.deps.packages.iter()),
    ) {
        let pkg_name = spec.name().to_string();
        if seen_specs.insert(pkg_name) {
            declared_specs.push(spec.clone());
        }
    }
    let system_pkg_names: Vec<String> = declared_specs
        .iter()
        .filter(|p| p.is_system())
        .map(|p| p.name().to_string())
        .collect();

    let pm = pkg::detect_for_plan(&env, &system_pkg_names)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let plan_result = build_plan_with_state(
        selected,
        root,
        &default_target,
        &all,
        &env,
        profile_packages,
        pm.as_deref(),
        exclusions,
        &state,
    )
    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let plan = &plan_result.actions;

    // Profile expansion already validated exclusions against unfiltered profile entries;
    // prefer those warnings over the plan's filtered view.
    let warnings = match &selection.warnings {
        Some(warnings) => warnings,
        None => &plan_result.warnings,
    };
    for warning in warnings {
        println!("{warning}");
    }
    print_plan(plan);
    if dry_run {
        return Ok(());
    }

    // Interactive confirmation with the final tree before mutating the filesystem.
    if !yes && std::io::stdin().is_terminal() {
        let tree = match profile {
            Some(name) => {
                build_profile_tree(name, &profiles, &all, exclusions)
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?
                    .root
            }
            None => build_selection_tree(&ordered, &all, exclusions),
        };
        print!("{}", render_tree(&tree));
        let confirmed = inquirers::widgets::Confirm::new("Apply this plan?")
            .default_value(false)
            .prompt()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        if !confirmed {
            println!("Cancelled.");
            return Ok(());
        }
    }

    // Mark reversibility up front based on recipe hooks (shell => not reversible).
    let mut seen = HashSet::new();
    for action in plan {
        let name = match action {
            Action::RunPreHook { recipe, .. }
            | Action::RunPostHook { recipe, .. }
            | Action::Symlink { recipe, .. }
            | Action::Copy { recipe, .. }
            | Action::Skip { recipe, .. }
            | Action::Conflict { recipe, .. } => recipe,
            Action::InstallSystemPackages { .. }
            | Action::RunPackageSetup { .. }
            | Action::InstallCargo { .. }
            | Action::InstallGit { .. } => continue,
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
    execute_plan_with_packages(plan, &mut state, &backup_root, &resolver, pm.as_deref())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    for name in &ordered {
        let names: Vec<String> = all[name]
            .recipe
            .deps
            .packages
            .iter()
            .map(|p| p.name().to_string())
            .collect();
        state.set_recipe_packages(name, &names);
    }
    let profile_pkg_names: Vec<String> = profile_packages
        .iter()
        .map(|p| p.name().to_string())
        .collect();
    state.set_profile_packages(&profile_pkg_names);
    let mut installed_by_cfgr: HashSet<String> = HashSet::new();
    let mut sources: HashMap<String, model::PackageSource> = HashMap::new();
    for spec in &declared_specs {
        sources.insert(spec.name().to_string(), spec.source());
    }
    for action in plan {
        match action {
            Action::InstallSystemPackages { packages, .. } => {
                for p in packages {
                    installed_by_cfgr.insert(p.clone());
                    sources.insert(p.clone(), model::PackageSource::System);
                }
            }
            Action::InstallCargo { name, .. } => {
                installed_by_cfgr.insert(name.clone());
                sources.insert(name.clone(), model::PackageSource::Cargo);
            }
            Action::InstallGit { name, .. } => {
                installed_by_cfgr.insert(name.clone());
                sources.insert(name.clone(), model::PackageSource::Git);
            }
            _ => {}
        }
    }
    state.sync_managed_packages(&installed_by_cfgr, &sources);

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

fn declared_system_packages(
    all: &HashMap<String, discovery::RecipeEntry>,
    profiles: &HashMap<String, Profile>,
    state: &State,
) -> HashSet<String> {
    let mut declared: HashSet<String> = all
        .values()
        .flat_map(|entry| entry.recipe.deps.packages.iter())
        .chain(profiles.values().flat_map(|p| p.packages.iter()))
        .filter(|spec| spec.is_system())
        .map(|spec| spec.name().to_string())
        .collect();
    for pkg in state.declared_packages() {
        let source = state
            .package_source(&pkg)
            .unwrap_or(model::PackageSource::System);
        if source == model::PackageSource::System {
            declared.insert(pkg);
        }
    }
    declared
}

fn cmd_doctor(root: &Path) -> Result<()> {
    let all = discover_recipes(root)
        .with_context(|| format!("failed to discover recipes in {}", root.display()))?;
    let profiles = load_profiles(root)
        .with_context(|| format!("failed to load profiles in {}", root.display()))?;
    let env = SystemEnv;
    let state_path = default_state_path(&env)?;
    let state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;

    let declared = declared_system_packages(&all, &profiles, &state);

    let pm = pkg::detect_package_manager(&env).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let explicit = pm
        .list_explicit()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let unaccounted = pkg::unaccounted_explicit(&explicit, &declared);

    if unaccounted.is_empty() {
        println!("No unaccounted explicit packages.");
    } else {
        for pkg in unaccounted {
            println!("{pkg}");
        }
    }
    Ok(())
}

struct SelectedRecipes {
    recipes: Vec<String>,
    packages: Vec<model::PackageSpec>,
    /// `Some` for profile mode, where exclusions were validated against raw profile contents.
    warnings: Option<Vec<String>>,
}

fn resolve_selected_recipes(
    recipes: &[String],
    profile: Option<&str>,
    profiles: &HashMap<String, Profile>,
    all: &HashMap<String, discovery::RecipeEntry>,
    state: &State,
    exclusions: &Exclusions,
) -> Result<SelectedRecipes> {
    if let Some(profile_name) = profile {
        if !recipes.is_empty() {
            anyhow::bail!("use either explicit recipes or --profile, not both");
        }
        let expanded = expand_profile_with_exclusions(profile_name, profiles, all, exclusions)
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        return Ok(SelectedRecipes {
            recipes: expanded.recipes,
            packages: expanded.packages,
            warnings: Some(expanded.warnings),
        });
    }

    if !recipes.is_empty() {
        let filtered: Vec<String> = recipes
            .iter()
            .filter(|r| !exclusions.recipes.contains(*r))
            .cloned()
            .collect();
        return Ok(SelectedRecipes {
            recipes: filtered,
            packages: Vec::new(),
            warnings: None,
        });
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
        if !exclusions.recipes.contains(&name) {
            selected.push(name);
        }
    }
    Ok(SelectedRecipes {
        recipes: selected,
        packages: Vec::new(),
        warnings: None,
    })
}

fn cmd_remove(recipes: &[String], force: bool, purge_packages: bool) -> Result<()> {
    let env = SystemEnv;
    let state_path = default_state_path(&env)?;
    let mut state = load_state(&state_path)
        .with_context(|| format!("failed to load state from {}", state_path.display()))?;

    let pm = if purge_packages {
        Some(pkg::detect_package_manager(&env).map_err(|e| anyhow::anyhow!(e.to_string()))?)
    } else {
        pkg::detect_for_plan(&env, &[]).map_err(|e| anyhow::anyhow!(e.to_string()))?
    };

    remove_recipes_with_packages(recipes, &mut state, force, purge_packages, pm.as_deref())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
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
            Action::InstallSystemPackages { manager, packages } => {
                let names: Vec<String> = packages.iter().map(|p| format!("pkg:{p}")).collect();
                println!("[packages] install via {manager}: {}", names.join(", "));
            }
            Action::RunPackageSetup { name, commands } => {
                println!("[pkg:{name}] setup: {}", commands.join("; "));
            }
            Action::InstallCargo { name, url, .. } => {
                println!("[packages] cargo install --git {url} (pkg:{name})");
            }
            Action::InstallGit {
                name, url, build, ..
            } => {
                println!("[packages] git install pkg:{name} from {url} ({build})");
            }
            Action::RunPreHook { recipe, hook } => {
                println!("[cfg:{recipe}] prehook: {}", format_hook(hook));
            }
            Action::Symlink { recipe, src, dst } => {
                println!(
                    "[cfg:{recipe}] symlink {} -> {}",
                    src.display(),
                    dst.display()
                );
            }
            Action::Copy { recipe, src, dst } => {
                println!("[cfg:{recipe}] copy {} -> {}", src.display(), dst.display());
            }
            Action::Skip {
                recipe,
                dst,
                reason,
            } => {
                println!("[cfg:{recipe}] skip {} ({reason})", dst.display());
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
                    "[cfg:{recipe}] conflict ({mode}) {} -> {} [{}]",
                    src.display(),
                    dst.display(),
                    format_conflict(kind)
                );
            }
            Action::RunPostHook { recipe, hook } => {
                println!("[cfg:{recipe}] posthook: {}", format_hook(hook));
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
    if !recipe.deps.packages.is_empty() {
        let names: Vec<String> = recipe
            .deps
            .packages
            .iter()
            .map(|p| {
                let mut label = format!("pkg:{}", p.name());
                if let Some(provider) = p.provider_label() {
                    label.push_str(&format!(" ({provider})"));
                }
                if p.has_setup() {
                    label.push_str(" (+setup)");
                }
                label
            })
            .collect();
        println!("  deps.packages: {}", names.join(", "));
    }
    if !recipe.deps.recipes.is_empty() {
        let names: Vec<String> = recipe
            .deps
            .recipes
            .iter()
            .map(|r| format!("cfg:{r}"))
            .collect();
        println!("  deps.recipes: {}", names.join(", "));
    }
    if !recipe.deps.files.is_empty() {
        let names: Vec<String> = recipe
            .deps
            .files
            .iter()
            .map(|f| format!("file:{f}"))
            .collect();
        println!("  deps.files: {}", names.join(", "));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Deps, PackageSource, PackageSpec};
    use crate::state::ManagedPackage;

    #[test]
    fn t89_doctor_excludes_cargo_and_git_packages() {
        let mut all = HashMap::new();
        all.insert(
            "r".to_string(),
            discovery::RecipeEntry {
                name: "r".to_string(),
                source_dir: PathBuf::from("/tmp/r"),
                recipe: Recipe {
                    deps: Deps {
                        packages: vec![
                            PackageSpec::System("ripgrep".to_string()),
                            PackageSpec::Cargo {
                                name: "herdr".to_string(),
                                cargo: "https://example/herdr".to_string(),
                                bin: None,
                            },
                        ],
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
        );
        let mut profiles = HashMap::new();
        profiles.insert(
            "work".to_string(),
            Profile {
                packages: vec![
                    PackageSpec::SystemDetailed {
                        name: "rustup".to_string(),
                        setup: vec!["rustup default stable".to_string()],
                    },
                    PackageSpec::Git {
                        name: "mytool".to_string(),
                        git: "https://example/mytool".to_string(),
                        build: "make".to_string(),
                        bin: "mytool".to_string(),
                    },
                ],
                ..Default::default()
            },
        );
        let mut state = State {
            profile_packages: vec!["herdr".to_string(), "mytool".to_string()],
            ..Default::default()
        };
        state.managed_packages.insert(
            "herdr".to_string(),
            ManagedPackage {
                owned: true,
                refcount: 1,
                source: PackageSource::Cargo,
                setup_done: false,
            },
        );
        state.managed_packages.insert(
            "mytool".to_string(),
            ManagedPackage {
                owned: true,
                refcount: 1,
                source: PackageSource::Git,
                setup_done: false,
            },
        );

        let declared = declared_system_packages(&all, &profiles, &state);
        assert!(declared.contains("ripgrep"));
        assert!(declared.contains("rustup"));
        assert!(!declared.contains("herdr"));
        assert!(!declared.contains("mytool"));
    }
}
