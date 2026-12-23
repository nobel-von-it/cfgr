use crate::discovery::RecipeEntry;
use crate::env::{EnvError, EnvProvider, expand_path};
use crate::model::{Hook, LinkMode, LinkSpec, Recipe};
use crate::state::State;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictKind {
    OwnedByOtherRecipe(String), // symlink points into another recipe under configs_root
    ForeignSymlink(PathBuf),    // symlink points outside configs_root
    RealFileOrDir,              // real file or directory
    BrokenSymlink(PathBuf),     // symlink target does not exist
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DestinationState {
    Missing,
    AlreadyCorrect,
    Conflict(ConflictKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    RunPreHook {
        recipe: String,
        hook: ResolvedHook,
    },
    Symlink {
        recipe: String,
        src: PathBuf,
        dst: PathBuf,
    },
    Copy {
        recipe: String,
        src: PathBuf,
        dst: PathBuf,
    },
    Skip {
        recipe: String,
        dst: PathBuf,
        reason: String,
    },
    Conflict {
        recipe: String,
        src: PathBuf,
        dst: PathBuf,
        mode: LinkMode,
        kind: ConflictKind,
    },
    RunPostHook {
        recipe: String,
        hook: ResolvedHook,
    },
}

pub use crate::hooks::ResolvedHook;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[allow(dead_code)] // variants used in later sprints (profiles/hooks/exec)
pub enum PlanError {
    #[error("Missing recipe: {0}")]
    MissingRecipe(String),
    #[error("Cyclic dependency detected: {0}")]
    CyclicDependency(String),
    #[error("Cyclic profile detected: {0}")]
    CyclicProfile(String),
    #[error("Environment error: {0}")]
    Env(#[from] EnvError),
    #[error("Invalid path: {0}")]
    InvalidPath(String),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequireError {
    #[error("Recipe '{recipe}' requires missing binary '{binary}'")]
    MissingBinary { recipe: String, binary: String },
    #[error("Recipe '{recipe}' requires missing path '{path}'")]
    MissingPath { recipe: String, path: String },
    #[error("Recipe '{recipe}' has invalid requires path '{raw}': {reason}")]
    InvalidPath {
        recipe: String,
        raw: String,
        reason: String,
    },
}

/// Builds DAG by `depends_on`, checks missing deps/cycles.
/// Returns recipe names in install order (dependencies before dependents).
pub fn resolve_order(
    selected: &[String],
    all_recipes: &HashMap<String, RecipeEntry>,
) -> Result<Vec<String>, PlanError> {
    // Validate selected exist
    for name in selected {
        if !all_recipes.contains_key(name) {
            return Err(PlanError::MissingRecipe(name.clone()));
        }
    }

    // Collect closure of selected + dependencies (DFS), while validating existence.
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = Vec::new();
    let mut order_seed: Vec<String> = Vec::new();

    fn visit(
        name: &str,
        all: &HashMap<String, RecipeEntry>,
        visited: &mut HashSet<String>,
        stack: &mut Vec<String>,
        order_seed: &mut Vec<String>,
    ) -> Result<(), PlanError> {
        if visited.contains(name) {
            return Ok(());
        }
        if stack.iter().any(|n| n == name) {
            // Build cycle path for message
            let mut cycle = stack.clone();
            cycle.push(name.to_string());
            // Trim to cycle start
            if let Some(pos) = cycle.iter().position(|n| n == name) {
                cycle = cycle[pos..].to_vec();
            }
            return Err(PlanError::CyclicDependency(cycle.join(" -> ")));
        }
        let entry = all
            .get(name)
            .ok_or_else(|| PlanError::MissingRecipe(name.to_string()))?;

        stack.push(name.to_string());
        for dep in &entry.recipe.depends_on {
            if !all.contains_key(dep) {
                return Err(PlanError::MissingRecipe(dep.clone()));
            }
            visit(dep, all, visited, stack, order_seed)?;
        }
        stack.pop();
        visited.insert(name.to_string());
        order_seed.push(name.to_string());
        Ok(())
    }

    // Preserve selection order as traversal roots; dedupe roots.
    let mut seen_root: HashSet<String> = HashSet::new();
    for name in selected {
        if seen_root.insert(name.clone()) {
            visit(name, all_recipes, &mut visited, &mut stack, &mut order_seed)?;
        }
    }

    // order_seed is post-order (deps before dependents) which is exactly install order.
    // Dedupe while preserving order (should already be unique, but be safe).
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for name in order_seed {
        if seen.insert(name.clone()) {
            out.push(name);
        }
    }
    Ok(out)
}

/// Checks `requires` for all recipes in plan. Collects ALL errors.
pub fn validate_requires(
    ordered: &[String],
    all_recipes: &HashMap<String, RecipeEntry>,
    env: &dyn EnvProvider,
) -> Result<(), Vec<RequireError>> {
    let mut errors: Vec<RequireError> = Vec::new();

    for name in ordered {
        let Some(entry) = all_recipes.get(name) else {
            // Should not happen if resolve_order was used, but don't panic.
            errors.push(RequireError::InvalidPath {
                recipe: name.clone(),
                raw: name.clone(),
                reason: "recipe missing during requires validation".to_string(),
            });
            continue;
        };
        let req = &entry.recipe.requires;

        for bin in &req.binaries {
            if !binary_in_path(bin, env) {
                errors.push(RequireError::MissingBinary {
                    recipe: name.clone(),
                    binary: bin.clone(),
                });
            }
        }

        for raw_path in &req.paths {
            match expand_path(raw_path, env) {
                Ok(p) => {
                    if !p.exists() {
                        errors.push(RequireError::MissingPath {
                            recipe: name.clone(),
                            path: p.display().to_string(),
                        });
                    }
                }
                Err(e) => errors.push(RequireError::InvalidPath {
                    recipe: name.clone(),
                    raw: raw_path.clone(),
                    reason: e.to_string(),
                }),
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn push_link_action(
    actions: &mut Vec<Action>,
    recipe_name: &str,
    src: PathBuf,
    dst: PathBuf,
    mode: LinkMode,
    kind: DestinationState,
) {
    match kind {
        DestinationState::Missing => match mode {
            LinkMode::Symlink => actions.push(Action::Symlink {
                recipe: recipe_name.to_string(),
                src,
                dst,
            }),
            LinkMode::Copy => actions.push(Action::Copy {
                recipe: recipe_name.to_string(),
                src,
                dst,
            }),
        },
        DestinationState::AlreadyCorrect => actions.push(Action::Skip {
            recipe: recipe_name.to_string(),
            dst,
            reason: "already up to date".to_string(),
        }),
        DestinationState::Conflict(conflict_kind) => actions.push(Action::Conflict {
            recipe: recipe_name.to_string(),
            src,
            dst,
            mode,
            kind: conflict_kind,
        }),
    }
}

fn classify_destination(
    src: &Path,
    dst: &Path,
    mode: LinkMode,
    configs_root: &Path,
) -> DestinationState {
    let meta = match std::fs::symlink_metadata(dst) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return DestinationState::Missing,
        Err(_) => {
            // If we can't stat it, treat as conflict to be safe.
            return DestinationState::Conflict(ConflictKind::RealFileOrDir);
        }
    };

    if meta.file_type().is_symlink() {
        let link_target = match std::fs::read_link(dst) {
            Ok(t) => t,
            Err(_) => {
                return DestinationState::Conflict(ConflictKind::BrokenSymlink(PathBuf::from(
                    "<unreadable>",
                )));
            }
        };
        // Resolve relative link target against dst parent for comparison.
        let resolved_target = if link_target.is_absolute() {
            link_target.clone()
        } else {
            dst.parent()
                .unwrap_or_else(|| Path::new(""))
                .join(&link_target)
        };

        // Correctness check for symlink mode.
        if mode == LinkMode::Symlink && paths_equivalent(&resolved_target, src) {
            return DestinationState::AlreadyCorrect;
        }

        // Broken symlink?
        if std::fs::symlink_metadata(&resolved_target).is_err() && !resolved_target.exists() {
            return if let Some(owner) =
                owning_recipe_name(&link_target, &resolved_target, configs_root)
            {
                DestinationState::Conflict(ConflictKind::OwnedByOtherRecipe(owner))
            } else {
                DestinationState::Conflict(ConflictKind::BrokenSymlink(link_target))
            };
        }

        if let Some(owner) = owning_recipe_name(&link_target, &resolved_target, configs_root) {
            return DestinationState::Conflict(ConflictKind::OwnedByOtherRecipe(owner));
        }
        return DestinationState::Conflict(ConflictKind::ForeignSymlink(link_target));
    }

    // Real file or directory (or any non-symlink existing target).
    // For copy mode, existing destination is a conflict/review point in plan phase.
    if mode == LinkMode::Copy {
        // Future: could detect identical content as AlreadyCorrect; keep conservative for now.
    }
    DestinationState::Conflict(ConflictKind::RealFileOrDir)
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    // Prefer canonicalize when possible; fall back to lexical normalization.
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => normalize_lexical(a) == normalize_lexical(b),
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn owning_recipe_name(
    link_target: &Path,
    resolved_target: &Path,
    configs_root: &Path,
) -> Option<String> {
    // Check both the raw (possibly absolute) and resolved target.
    for candidate in [resolved_target, link_target] {
        let candidate = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            continue;
        };
        if let Ok(rel) = candidate.strip_prefix(configs_root)
            && let Some(first) = rel.components().next()
        {
            let name = first.as_os_str().to_string_lossy().to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    // Also try to canonicalize configs_root for comparison.
    if let (Ok(root), Ok(target)) = (
        std::fs::canonicalize(configs_root),
        std::fs::canonicalize(resolved_target),
    ) && let Ok(rel) = target.strip_prefix(&root)
        && let Some(first) = rel.components().next()
    {
        let name = first.as_os_str().to_string_lossy().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

fn resolve_hook(
    hook: &Hook,
    recipe_dir: &Path,
    env: &dyn EnvProvider,
) -> Result<ResolvedHook, PlanError> {
    crate::hooks::resolve_hook(hook, recipe_dir, env).map_err(PlanError::from)
}
fn binary_in_path(bin: &str, env: &dyn EnvProvider) -> bool {
    // If it contains a slash, treat as path.
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    let Some(path_var) = env.get("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Expands a profile with inheritance support and cycle detection.
pub fn expand_profile(
    profile_name: &str,
    profiles: &HashMap<String, Vec<String>>,
    all_recipes: &HashMap<String, RecipeEntry>,
) -> Result<Vec<String>, PlanError> {
    if !profiles.contains_key(profile_name) {
        return Err(PlanError::InvalidPath(format!(
            "missing profile: {profile_name}"
        )));
    }

    fn visit(
        token: &str,
        profiles: &HashMap<String, Vec<String>>,
        all_recipes: &HashMap<String, RecipeEntry>,
        stack: &mut Vec<String>,
        memo: &mut HashMap<String, Vec<String>>,
        out: &mut Vec<String>,
        seen_out: &mut HashSet<String>,
    ) -> Result<(), PlanError> {
        if let Some(cached) = memo.get(token) {
            for r in cached {
                if seen_out.insert(r.clone()) {
                    out.push(r.clone());
                }
            }
            return Ok(());
        }

        if let Some(items) = profiles.get(token) {
            if stack.iter().any(|s| s == token) {
                let mut cycle = stack.clone();
                cycle.push(token.to_string());
                if let Some(pos) = cycle.iter().position(|n| n == token) {
                    cycle = cycle[pos..].to_vec();
                }
                return Err(PlanError::CyclicProfile(cycle.join(" -> ")));
            }
            stack.push(token.to_string());
            let mut expanded: Vec<String> = Vec::new();
            let mut seen_local: HashSet<String> = HashSet::new();
            for item in items {
                let mut nested_out = Vec::new();
                let mut nested_seen = HashSet::new();
                visit(
                    item,
                    profiles,
                    all_recipes,
                    stack,
                    memo,
                    &mut nested_out,
                    &mut nested_seen,
                )?;
                for r in nested_out {
                    if seen_local.insert(r.clone()) {
                        expanded.push(r.clone());
                    }
                }
            }
            stack.pop();
            memo.insert(token.to_string(), expanded.clone());
            for r in expanded {
                if seen_out.insert(r.clone()) {
                    out.push(r);
                }
            }
            return Ok(());
        }

        if !all_recipes.contains_key(token) {
            return Err(PlanError::MissingRecipe(token.to_string()));
        }
        if seen_out.insert(token.to_string()) {
            out.push(token.to_string());
        }
        Ok(())
    }

    let mut out = Vec::new();
    let mut seen_out = HashSet::new();
    let mut stack = Vec::new();
    let mut memo = HashMap::new();
    visit(
        profile_name,
        profiles,
        all_recipes,
        &mut stack,
        &mut memo,
        &mut out,
        &mut seen_out,
    )?;
    Ok(out)
}

/// Main planning function (read-only).
pub fn build_plan(
    selected: &[String],
    configs_root: &Path,
    default_target_dir: &Path,
    all_recipes: &HashMap<String, RecipeEntry>,
    _state: &State,
    env: &dyn EnvProvider,
) -> Result<Vec<Action>, PlanError> {
    let ordered = resolve_order(selected, all_recipes)?;
    let mut actions: Vec<Action> = Vec::new();

    // Validate requires first (aggregate). Map to PlanError by joining? Spec returns Result<(), Vec<RequireError>>
    // but build_plan returns PlanError. We'll encode as a single PlanError with details.
    if let Err(req_errs) = validate_requires(&ordered, all_recipes, env) {
        let msg = req_errs
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(PlanError::InvalidPath(format!("requires failed: {msg}")));
    }

    for name in &ordered {
        let entry = all_recipes
            .get(name)
            .ok_or_else(|| PlanError::MissingRecipe(name.clone()))?;
        let recipe = &entry.recipe;

        // Resolve hooks (env expansion) in plan phase.
        for hook in &recipe.prehook {
            actions.push(Action::RunPreHook {
                recipe: name.clone(),
                hook: resolve_hook(hook, &entry.source_dir, env)?,
            });
        }

        let target_base = resolve_recipe_target(name, recipe, default_target_dir, env)?;
        plan_links_for_recipe(
            name,
            &entry.source_dir,
            &target_base,
            recipe,
            configs_root,
            env,
            &mut actions,
        )?;

        for hook in &recipe.posthook {
            actions.push(Action::RunPostHook {
                recipe: name.clone(),
                hook: resolve_hook(hook, &entry.source_dir, env)?,
            });
        }
    }

    Ok(actions)
}

fn resolve_recipe_target(
    name: &str,
    recipe: &Recipe,
    default_target: &Path,
    env: &dyn EnvProvider,
) -> Result<PathBuf, PlanError> {
    match &recipe.target {
        Some(t) => {
            if is_plain_single_component_target(t) {
                // Convenience shorthand: "nvim" -> <default_target_dir>/nvim
                // (e.g. ~/.config/nvim). Absolute/explicit paths keep full control.
                return Ok(default_target.join(t));
            }
            Ok(expand_path(t, env)?)
        }
        None => Ok(default_target.join(name)),
    }
}

fn is_plain_single_component_target(target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    // Absolute paths must never be guessed/rebased.
    if Path::new(target).is_absolute() {
        return false;
    }
    // Explicit home/env/relative/multi-segment forms are handled by normal expansion.
    if target.starts_with('~') || target.starts_with('$') {
        return false;
    }
    if target.contains('/') || target.contains('\\') {
        return false;
    }
    // Also avoid "." / ".." being treated as names.
    if target == "." || target == ".." {
        return false;
    }
    true
}

fn plan_links_for_recipe(
    recipe_name: &str,
    source_dir: &Path,
    target_base: &Path,
    recipe: &Recipe,
    configs_root: &Path,
    env: &dyn EnvProvider,
    actions: &mut Vec<Action>,
) -> Result<(), PlanError> {
    if recipe.links.is_empty() {
        // Whole-directory default link: source_dir -> target_base
        let src = source_dir.to_path_buf();
        let dst = target_base.to_path_buf();
        push_link_action(
            actions,
            recipe_name,
            src.clone(),
            dst.clone(),
            LinkMode::Symlink,
            classify_destination(&src, &dst, LinkMode::Symlink, configs_root),
        );
        return Ok(());
    }

    // Deterministic order for stable plans/tests.
    let mut links: Vec<(&String, &LinkSpec)> = recipe.links.iter().collect();
    links.sort_by(|a, b| a.0.cmp(b.0));

    for (src_rel, spec) in links {
        let src = source_dir.join(src_rel);
        // Convention: src missing is a plan error (fail-fast) to avoid dangling symlinks.
        if std::fs::symlink_metadata(&src).is_err() {
            return Err(PlanError::InvalidPath(format!(
                "recipe '{recipe_name}' link source does not exist: {}",
                src.display()
            )));
        }
        let dst = expand_path(spec.dst(), env)?;
        let mode = spec.mode();
        let kind = classify_destination(&src, &dst, mode, configs_root);
        push_link_action(actions, recipe_name, src, dst, mode, kind);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::default_target_dir;
    use crate::model::{Recipe, Requires};
    use std::fs;
    use std::os::unix::fs as unix_fs;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn entry(name: &str, recipe: Recipe, root: &Path) -> (String, RecipeEntry) {
        (
            name.to_string(),
            RecipeEntry {
                name: name.to_string(),
                source_dir: root.join(name),
                recipe,
            },
        )
    }

    fn recipe_with_deps(deps: &[&str]) -> Recipe {
        Recipe {
            depends_on: deps.iter().map(|s| s.to_string()).collect(),
            ..Recipe::default()
        }
    }

    // DAG tests

    #[test]
    fn dag_01_linear_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for n in ["A", "B", "C"] {
            fs::create_dir_all(root.join(n)).unwrap();
        }
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["B"]), root)]);
        all.extend([entry("B", recipe_with_deps(&["C"]), root)]);
        all.extend([entry("C", recipe_with_deps(&[]), root)]);

        let order = resolve_order(&["A".to_string()], &all).unwrap();
        assert_eq!(order, vec!["C", "B", "A"]);
    }

    #[test]
    fn dag_02_diamond_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for n in ["A", "B", "C", "D"] {
            fs::create_dir_all(root.join(n)).unwrap();
        }
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["B", "C"]), root)]);
        all.extend([entry("B", recipe_with_deps(&["D"]), root)]);
        all.extend([entry("C", recipe_with_deps(&["D"]), root)]);
        all.extend([entry("D", recipe_with_deps(&[]), root)]);

        let order = resolve_order(&["A".to_string()], &all).unwrap();
        assert_eq!(order.iter().filter(|n| *n == "D").count(), 1);
        let pos = |name: &str| order.iter().position(|n| n == name).unwrap();
        assert!(pos("D") < pos("B"));
        assert!(pos("D") < pos("C"));
        assert!(pos("B") < pos("A"));
        assert!(pos("C") < pos("A"));
        assert_eq!(*order.last().unwrap(), "A");
    }

    #[test]
    fn dag_03_direct_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["B"]), root)]);
        all.extend([entry("B", recipe_with_deps(&["A"]), root)]);

        let err = resolve_order(&["A".to_string()], &all).unwrap_err();
        match err {
            PlanError::CyclicDependency(_) => {}
            other => panic!("expected CyclicDependency, got {other:?}"),
        }
    }

    #[test]
    fn dag_04_self_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["A"]), root)]);

        let err = resolve_order(&["A".to_string()], &all).unwrap_err();
        match err {
            PlanError::CyclicDependency(_) => {}
            other => panic!("expected CyclicDependency, got {other:?}"),
        }
    }

    #[test]
    fn dag_05_three_node_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["B"]), root)]);
        all.extend([entry("B", recipe_with_deps(&["C"]), root)]);
        all.extend([entry("C", recipe_with_deps(&["A"]), root)]);

        let err = resolve_order(&["A".to_string()], &all).unwrap_err();
        match err {
            PlanError::CyclicDependency(_) => {}
            other => panic!("expected CyclicDependency, got {other:?}"),
        }
    }

    #[test]
    fn dag_06_missing_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&["Ghost"]), root)]);

        let err = resolve_order(&["A".to_string()], &all).unwrap_err();
        assert_eq!(err, PlanError::MissingRecipe("Ghost".to_string()));
    }

    #[test]
    fn dag_07_missing_selected_recipe() {
        let all: HashMap<String, RecipeEntry> = HashMap::new();
        let err = resolve_order(&["mako".to_string()], &all).unwrap_err();
        assert_eq!(err, PlanError::MissingRecipe("mako".to_string()));
    }

    #[test]
    fn dag_08_duplicates_in_selection() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("A", recipe_with_deps(&[]), root)]);
        all.extend([entry("B", recipe_with_deps(&[]), root)]);

        let order =
            resolve_order(&["A".to_string(), "A".to_string(), "B".to_string()], &all).unwrap();
        assert_eq!(order.iter().filter(|n| *n == "A").count(), 1);
        assert_eq!(order.iter().filter(|n| *n == "B").count(), 1);
        assert_eq!(order.len(), 2);
    }

    // REQ tests

    #[test]
    fn req_01_aggregates_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry(
            "A",
            Recipe {
                requires: Requires {
                    binaries: vec!["foo_bin_xyz_definitely_missing".to_string()],
                    paths: vec![],
                },
                ..Recipe::default()
            },
            root,
        )]);
        all.extend([entry(
            "B",
            Recipe {
                requires: Requires {
                    binaries: vec![],
                    paths: vec!["/no/such/file/for/cfgr/test".to_string()],
                },
                ..Recipe::default()
            },
            root,
        )]);

        let e = env(&[("PATH", "")]);
        let errs = validate_requires(&["A".to_string(), "B".to_string()], &all, &e).unwrap_err();
        assert_eq!(errs.len(), 2);
    }

    #[test]
    fn req_02_paths_expand_env() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = root.join("config/fish");
        fs::create_dir_all(&cfg).unwrap();
        let req_file = cfg.join("yy.fish");
        fs::write(&req_file, "ok").unwrap();

        let mut all = HashMap::new();
        all.extend([entry(
            "fish",
            Recipe {
                requires: Requires {
                    binaries: vec![],
                    paths: vec!["$XDG_CONFIG_HOME/fish/yy.fish".to_string()],
                },
                ..Recipe::default()
            },
            root,
        )]);

        let e = env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", root.join("config").to_str().unwrap()),
        ]);
        let res = validate_requires(&["fish".to_string()], &all, &e);
        assert!(res.is_ok(), "expected ok, got {res:?}");
    }

    // FS / plan tests

    fn make_configs_root(tmp: &Path) -> PathBuf {
        let root = tmp.join("configs");
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn base_env(home: &Path) -> HashMap<String, String> {
        env(&[
            ("HOME", home.to_str().unwrap()),
            ("XDG_CONFIG_HOME", home.join(".config").to_str().unwrap()),
        ])
    }

    #[test]
    fn fs_01_clean_install_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // recipe dir exists
        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();
        fs::write(recipe_dir.join(".recipe.toml"), "").unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(
            plan.iter()
                .any(|a| matches!(a, Action::Symlink { recipe, src, dst }
            if recipe == "niri" && src == &recipe_dir && dst == &default_target.join("niri")))
        );
    }

    #[test]
    fn fs_02_idempotent_existing_correct_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();

        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();

        let dst = home.join(".config/niri");
        unix_fs::symlink(&recipe_dir, &dst).unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(
            plan.iter()
                .any(|a| matches!(a, Action::Skip { recipe, dst: d, .. }
            if recipe == "niri" && d == &dst))
        );
        assert!(!plan.iter().any(|a| matches!(a, Action::Symlink { .. })));
    }

    #[test]
    fn fs_03_conflict_owned_by_other_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();

        let minvim_dir = configs.join("minvim");
        let litex_dir = configs.join("litex");
        fs::create_dir_all(&minvim_dir).unwrap();
        fs::create_dir_all(&litex_dir).unwrap();

        let dst = home.join(".config/nvim");
        // Existing symlink points into configs_root/minvim (owned by minvim)
        unix_fs::symlink(&minvim_dir, &dst).unwrap();

        let mut all = HashMap::new();
        all.extend([entry(
            "litex",
            Recipe {
                target: Some("$XDG_CONFIG_HOME/nvim".to_string()),
                ..Recipe::default()
            },
            &configs,
        )]);
        all.extend([entry("minvim", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["litex".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Conflict { recipe, kind: ConflictKind::OwnedByOtherRecipe(owner), .. }
            if recipe == "litex" && owner == "minvim"
        )));
    }

    #[test]
    fn fs_04_conflict_foreign_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();

        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();

        let foreign = tmp.path().join("other");
        fs::create_dir_all(&foreign).unwrap();
        let dst = home.join(".config/niri");
        unix_fs::symlink(&foreign, &dst).unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Conflict { recipe, kind: ConflictKind::ForeignSymlink(_), .. }
            if recipe == "niri"
        )));
    }

    #[test]
    fn fs_05_conflict_real_file_or_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config/niri")).unwrap(); // real dir at dst

        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Conflict { recipe, kind: ConflictKind::RealFileOrDir, .. }
            if recipe == "niri"
        )));
    }

    #[test]
    fn fs_06_conflict_broken_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();

        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();

        let dst = home.join(".config/niri");
        unix_fs::symlink(tmp.path().join("nope/missing"), &dst).unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Conflict { recipe, kind: ConflictKind::BrokenSymlink(_), .. }
            if recipe == "niri"
        )));
    }

    #[test]
    fn tgt_01_single_name_target_uses_default_target_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let recipe_dir = configs.join("minvim");
        fs::create_dir_all(&recipe_dir).unwrap();

        let mut all = HashMap::new();
        all.extend([entry(
            "minvim",
            Recipe {
                target: Some("nvim".to_string()),
                ..Recipe::default()
            },
            &configs,
        )]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["minvim".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Symlink { recipe, src, dst }
            if recipe == "minvim" && src == &recipe_dir && dst == &home.join(".config/nvim")
        )));
    }

    #[test]
    fn tgt_02_absolute_target_is_not_rebased() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let recipe_dir = configs.join("nvim");
        fs::create_dir_all(&recipe_dir).unwrap();
        let abs = tmp.path().join("custom/nvim-target");

        let mut all = HashMap::new();
        all.extend([entry(
            "nvim",
            Recipe {
                target: Some(abs.to_string_lossy().to_string()),
                ..Recipe::default()
            },
            &configs,
        )]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["nvim".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Symlink { dst, .. } if dst == &abs
        )));
    }

    #[test]
    fn tgt_03_explicit_relative_target_is_not_rebased() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let recipe_dir = configs.join("nvim");
        fs::create_dir_all(&recipe_dir).unwrap();

        let mut all = HashMap::new();
        all.extend([entry(
            "nvim",
            Recipe {
                target: Some("custom/nvim".to_string()),
                ..Recipe::default()
            },
            &configs,
        )]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();
        let plan = build_plan(
            &["nvim".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();

        assert!(plan.iter().any(|a| matches!(
            a,
            Action::Symlink { dst, .. } if dst == &PathBuf::from("custom/nvim")
        )));
    }

    #[test]
    fn prf_01_profile_inheritance() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("fish", Recipe::default(), root)]);
        all.extend([entry("niri", Recipe::default(), root)]);

        let mut profiles: HashMap<String, Vec<String>> = HashMap::new();
        profiles.insert("base".to_string(), vec!["fish".to_string()]);
        profiles.insert(
            "desktop".to_string(),
            vec!["base".to_string(), "niri".to_string()],
        );

        let got = expand_profile("desktop", &profiles, &all).unwrap();
        assert_eq!(got, vec!["fish".to_string(), "niri".to_string()]);
    }

    #[test]
    fn prf_02_profile_diamond_dedup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("x", Recipe::default(), root)]);

        let mut profiles: HashMap<String, Vec<String>> = HashMap::new();
        profiles.insert("a".to_string(), vec!["x".to_string()]);
        profiles.insert("b".to_string(), vec!["a".to_string()]);
        profiles.insert("c".to_string(), vec!["a".to_string()]);
        profiles.insert("d".to_string(), vec!["b".to_string(), "c".to_string()]);

        let got = expand_profile("d", &profiles, &all).unwrap();
        assert_eq!(got, vec!["x".to_string()]);
    }

    #[test]
    fn prf_03_profile_cycle() {
        let all: HashMap<String, RecipeEntry> = HashMap::new();
        let mut profiles: HashMap<String, Vec<String>> = HashMap::new();
        profiles.insert("a".to_string(), vec!["b".to_string()]);
        profiles.insert("b".to_string(), vec!["a".to_string()]);

        let err = expand_profile("a", &profiles, &all).unwrap_err();
        match err {
            PlanError::CyclicProfile(_) => {}
            other => panic!("expected CyclicProfile, got {other:?}"),
        }
    }

    #[test]
    fn prf_04_profile_missing_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("fish", Recipe::default(), root)]);

        let mut profiles: HashMap<String, Vec<String>> = HashMap::new();
        profiles.insert(
            "base".to_string(),
            vec!["fish".to_string(), "ghost".to_string()],
        );

        let err = expand_profile("base", &profiles, &all).unwrap_err();
        assert_eq!(err, PlanError::MissingRecipe("ghost".to_string()));
    }

    #[test]
    fn fs_07_build_plan_is_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let configs = make_configs_root(tmp.path());
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        // pre-existing real file to create conflict path
        fs::write(home.join(".config/niri"), "old").unwrap();

        let recipe_dir = configs.join("niri");
        fs::create_dir_all(&recipe_dir).unwrap();
        fs::write(recipe_dir.join("config.kdl"), "kdl").unwrap();

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let e = base_env(&home);
        let default_target = default_target_dir(&e).unwrap();

        let before = snapshot_tree(tmp.path());
        let _ = build_plan(
            &["niri".to_string()],
            &configs,
            &default_target,
            &all,
            &State::default(),
            &e,
        )
        .unwrap();
        let after = snapshot_tree(tmp.path());

        assert_eq!(before, after);
    }

    fn snapshot_tree(root: &Path) -> Vec<(String, SnapshotEntry)> {
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum SnapshotEntry {
        Dir,
        File(Vec<u8>),
        Symlink(PathBuf),
    }

    fn walk(base: &Path, cur: &Path, out: &mut Vec<(String, SnapshotEntry)>) {
        let mut entries: Vec<_> = fs::read_dir(cur).unwrap().map(|e| e.unwrap()).collect();
        entries.sort_by_key(|e| e.path());
        for e in entries {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().to_string();
            let meta = fs::symlink_metadata(&p).unwrap();
            let ft = meta.file_type();
            if ft.is_symlink() {
                out.push((rel, SnapshotEntry::Symlink(fs::read_link(&p).unwrap())));
            } else if ft.is_dir() {
                out.push((rel.clone(), SnapshotEntry::Dir));
                walk(base, &p, out);
            } else {
                out.push((rel, SnapshotEntry::File(fs::read(&p).unwrap())));
            }
        }
    }
}
