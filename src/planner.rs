use crate::discovery::RecipeEntry;
use crate::env::{EnvError, EnvProvider, expand_path};
use crate::model::{Hook, LinkMode, LinkSpec, Profile, Recipe};
use crate::pkg::PackageManager;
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
    InstallPackages {
        manager: String,
        packages: Vec<String>,
    },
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
pub enum PlanError {
    #[error("Missing recipe: {0}")]
    MissingRecipe(String),
    #[error("Missing profile: {0}")]
    MissingProfile(String),
    #[error("Cyclic dependency detected: {0}")]
    CyclicDependency(String),
    #[error("Cyclic profile detected: {0}")]
    CyclicProfile(String),
    #[error("Cannot exclude {name}: required by {required_by}")]
    CannotExclude { name: String, required_by: String },
    #[error("Environment error: {0}")]
    Env(#[from] EnvError),
    #[error("Invalid path: {0}")]
    InvalidPath(String),
    #[error("Package manager error: {0}")]
    PackageManager(String),
}

/// Names to filter out of the plan. CLI `-x` excludes a name from both recipes
/// and packages; profile `exclude_recipes` / `exclude_packages` are targeted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExcludeTarget {
    Recipe,
    Package,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exclusions {
    pub recipes: HashSet<String>,
    pub packages: HashSet<String>,
    /// Original tokens (with `cfg:` / `pkg:` prefix when typed) for precise warnings.
    tokens: Vec<String>,
    /// Tokens that actually filtered an inherited profile entry.
    matched: Vec<String>,
}

impl Exclusions {
    /// Parses CLI `-x` values. `cfg:name` targets recipe only, `pkg:name` targets
    /// package only, plain `name` targets both (legacy/universal behavior).
    pub fn from_cli(names: &[String]) -> Self {
        let mut out = Self::default();
        for raw in names {
            if let Some(name) = raw.strip_prefix("cfg:") {
                out.recipes.insert(name.to_string());
                out.push_token(raw);
            } else if let Some(name) = raw.strip_prefix("pkg:") {
                out.packages.insert(name.to_string());
                out.push_token(raw);
            } else if raw.starts_with('@') {
                // Profiles are not plan nodes; ignore as no-op target.
            } else {
                out.recipes.insert(raw.clone());
                out.packages.insert(raw.clone());
                out.push_token(raw);
            }
        }
        out
    }

    pub fn extend_recipes(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            self.push_token(&format!("cfg:{name}"));
            self.recipes.insert(name);
        }
    }

    pub fn extend_packages(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            self.push_token(&format!("pkg:{name}"));
            self.packages.insert(name);
        }
    }

    fn push_token(&mut self, raw: &str) {
        if !self.tokens.iter().any(|t| t == raw) {
            self.tokens.push(raw.to_string());
        }
    }

    fn mark_matched(&mut self, name: &str, target: ExcludeTarget) {
        for token in self.tokens.clone() {
            if self.matched.contains(&token) {
                continue;
            }
            let hit = if let Some(n) = token.strip_prefix("cfg:") {
                target == ExcludeTarget::Recipe && n == name
            } else if let Some(n) = token.strip_prefix("pkg:") {
                target == ExcludeTarget::Package && n == name
            } else {
                token == name
            };
            if hit {
                self.matched.push(token);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DepFileError {
    #[error("Recipe '{recipe}' requires missing file '{path}'")]
    MissingFile { recipe: String, path: String },
    #[error("Recipe '{recipe}' has invalid deps file '{raw}': {reason}")]
    InvalidPath {
        recipe: String,
        raw: String,
        reason: String,
    },
}

/// Builds DAG by `[deps].recipes`, checks missing deps/cycles.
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
        for dep in &entry.recipe.deps.recipes {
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

/// Checks `[deps].files` for all recipes in plan. Collects ALL errors.
pub fn validate_deps_files(
    ordered: &[String],
    all_recipes: &HashMap<String, RecipeEntry>,
    env: &dyn EnvProvider,
) -> Result<(), Vec<DepFileError>> {
    let mut errors: Vec<DepFileError> = Vec::new();

    for name in ordered {
        let Some(entry) = all_recipes.get(name) else {
            errors.push(DepFileError::InvalidPath {
                recipe: name.clone(),
                raw: name.clone(),
                reason: "recipe missing during deps validation".to_string(),
            });
            continue;
        };

        for raw_path in &entry.recipe.deps.files {
            match expand_path(raw_path, env) {
                Ok(p) => {
                    if !p.exists() {
                        errors.push(DepFileError::MissingFile {
                            recipe: name.clone(),
                            path: p.display().to_string(),
                        });
                    }
                }
                Err(e) => errors.push(DepFileError::InvalidPath {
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

/// Expands a profile from `profiles/*.toml` with `extends` inheritance and cycle detection.
#[allow(dead_code)] // spec API; exercised by unit tests
pub fn expand_profile(
    profile_name: &str,
    profiles: &HashMap<String, Profile>,
    all_recipes: &HashMap<String, RecipeEntry>,
) -> Result<Vec<String>, PlanError> {
    Ok(expand_profile_full(profile_name, profiles, all_recipes)?.recipes)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpandedProfile {
    pub recipes: Vec<String>,
    pub packages: Vec<String>,
    /// Recipes filtered out by profile/CLI excludes (for tree rendering).
    pub excluded_recipes: Vec<String>,
    /// Packages filtered out by profile/CLI excludes (for tree rendering).
    pub excluded_packages: Vec<String>,
    /// `[WARN]` messages for exclude names that matched nothing.
    pub warnings: Vec<String>,
}

#[allow(dead_code)] // spec API; exercised by unit tests
pub fn expand_profile_recipes(
    profile_name: &str,
    profiles: &HashMap<String, Profile>,
    all_recipes: &HashMap<String, RecipeEntry>,
) -> Result<Vec<String>, PlanError> {
    Ok(expand_profile_full(profile_name, profiles, all_recipes)?.recipes)
}

pub fn expand_profile_full(
    profile_name: &str,
    profiles: &HashMap<String, Profile>,
    all_recipes: &HashMap<String, RecipeEntry>,
) -> Result<ExpandedProfile, PlanError> {
    expand_profile_with_exclusions(profile_name, profiles, all_recipes, &Exclusions::default())
}

/// Expands a profile with `extends`, applying `exclude_recipes` / `exclude_packages`
/// from every profile in the inheritance chain plus CLI `extra` exclusions.
pub fn expand_profile_with_exclusions(
    profile_name: &str,
    profiles: &HashMap<String, Profile>,
    all_recipes: &HashMap<String, RecipeEntry>,
    extra: &Exclusions,
) -> Result<ExpandedProfile, PlanError> {
    if !profiles.contains_key(profile_name) {
        return Err(PlanError::MissingProfile(profile_name.to_string()));
    }

    fn visit(
        name: &str,
        profiles: &HashMap<String, Profile>,
        all_recipes: &HashMap<String, RecipeEntry>,
        stack: &mut Vec<String>,
        memo: &mut HashMap<String, RawProfile>,
    ) -> Result<RawProfile, PlanError> {
        if let Some(cached) = memo.get(name) {
            return Ok(cached.clone());
        }
        if stack.iter().any(|s| s == name) {
            let mut cycle = stack.clone();
            cycle.push(name.to_string());
            if let Some(pos) = cycle.iter().position(|n| n == name) {
                cycle = cycle[pos..].to_vec();
            }
            return Err(PlanError::CyclicProfile(cycle.join(" -> ")));
        }

        let profile = profiles
            .get(name)
            .ok_or_else(|| PlanError::MissingProfile(name.to_string()))?;

        stack.push(name.to_string());
        let mut out = RawProfile::default();
        let mut seen_recipes: HashSet<String> = HashSet::new();
        let mut seen_packages: HashSet<String> = HashSet::new();

        for parent in &profile.extends {
            let expanded_parent = visit(parent, profiles, all_recipes, stack, memo)?;
            for r in expanded_parent.recipes {
                if seen_recipes.insert(r.clone()) {
                    out.recipes.push(r);
                }
            }
            for p in expanded_parent.packages {
                if seen_packages.insert(p.clone()) {
                    out.packages.push(p);
                }
            }
            for r in expanded_parent.exclude_recipes {
                if out.exclude_recipes.insert(r.clone()) {
                    out.excluded_order_recipes.push(r);
                }
            }
            for p in expanded_parent.exclude_packages {
                if out.exclude_packages.insert(p.clone()) {
                    out.excluded_order_packages.push(p);
                }
            }
        }

        for recipe in &profile.recipes {
            if !all_recipes.contains_key(recipe) {
                return Err(PlanError::MissingRecipe(recipe.clone()));
            }
            if seen_recipes.insert(recipe.clone()) {
                out.recipes.push(recipe.clone());
            }
        }
        for pkg in &profile.packages {
            if seen_packages.insert(pkg.clone()) {
                out.packages.push(pkg.clone());
            }
        }
        for r in &profile.exclude_recipes {
            if out.exclude_recipes.insert(r.clone()) {
                out.excluded_order_recipes.push(r.clone());
            }
        }
        for p in &profile.exclude_packages {
            if out.exclude_packages.insert(p.clone()) {
                out.excluded_order_packages.push(p.clone());
            }
        }

        stack.pop();
        memo.insert(name.to_string(), out.clone());
        Ok(out)
    }

    let mut memo = HashMap::new();
    let mut stack = Vec::new();
    let raw = visit(profile_name, profiles, all_recipes, &mut stack, &mut memo)?;

    let mut exclusions = extra.clone();
    exclusions.extend_recipes(raw.exclude_recipes.clone());
    exclusions.extend_packages(raw.exclude_packages.clone());

    let mut active_recipes = Vec::new();
    for r in &raw.recipes {
        if exclusions.recipes.contains(r) {
            exclusions.mark_matched(r, ExcludeTarget::Recipe);
        } else {
            active_recipes.push(r.clone());
        }
    }
    let mut active_packages = Vec::new();
    for p in &raw.packages {
        if exclusions.packages.contains(p) {
            exclusions.mark_matched(p, ExcludeTarget::Package);
        } else {
            active_packages.push(p.clone());
        }
    }

    let warnings = validate_exclusions(
        &active_recipes,
        all_recipes,
        &exclusions,
        &raw.packages,
    )?;

    Ok(ExpandedProfile {
        recipes: active_recipes,
        packages: active_packages,
        excluded_recipes: raw
            .excluded_order_recipes
            .into_iter()
            .chain(extra.recipes.iter().cloned())
            .filter(|r| raw.recipes.contains(r))
            .collect(),
        excluded_packages: raw
            .excluded_order_packages
            .into_iter()
            .chain(extra.packages.iter().cloned())
            .filter(|p| raw.packages.contains(p))
            .collect(),
        warnings,
    })
}

/// Raw, pre-exclusion profile contents accumulated through `extends`.
#[derive(Debug, Clone, Default)]
struct RawProfile {
    recipes: Vec<String>,
    packages: Vec<String>,
    exclude_recipes: HashSet<String>,
    exclude_packages: HashSet<String>,
    excluded_order_recipes: Vec<String>,
    excluded_order_packages: Vec<String>,
}

/// Checks that exclusions do not drop a hard dependency (`[deps].recipes` or
/// `[deps].packages`) of any active recipe. Returns `[WARN]` messages for
/// exclusion names that do not match any known recipe or package.
pub fn validate_exclusions(
    active_recipes: &[String],
    all_recipes: &HashMap<String, RecipeEntry>,
    exclusions: &Exclusions,
    extra_known_packages: &[String],
) -> Result<Vec<String>, PlanError> {
    let ordered = resolve_order(active_recipes, all_recipes)?;

    for name in &ordered {
        let Some(entry) = all_recipes.get(name) else {
            continue;
        };
        for dep in &entry.recipe.deps.recipes {
            if exclusions.recipes.contains(dep) {
                return Err(PlanError::CannotExclude {
                    name: dep.clone(),
                    required_by: name.clone(),
                });
            }
        }
        for pkg in &entry.recipe.deps.packages {
            if exclusions.packages.contains(pkg) {
                return Err(PlanError::CannotExclude {
                    name: pkg.clone(),
                    required_by: name.clone(),
                });
            }
        }
    }

    let known_packages: HashSet<&str> = extra_known_packages
        .iter()
        .map(String::as_str)
        .chain(
            all_recipes
                .values()
                .flat_map(|e| e.recipe.deps.packages.iter().map(String::as_str)),
        )
        .chain(
            ordered
                .iter()
                .filter_map(|n| all_recipes.get(n))
                .flat_map(|e| e.recipe.deps.packages.iter().map(String::as_str)),
        )
        .collect();

    let warnings = exclusions
        .tokens
        .iter()
        .filter(|raw| {
            if exclusions.matched.contains(raw) {
                return false;
            }
            if let Some(name) = raw.strip_prefix("cfg:") {
                !all_recipes.contains_key(name)
            } else if let Some(name) = raw.strip_prefix("pkg:") {
                !known_packages.contains(name)
            } else {
                !all_recipes.contains_key(raw.as_str())
                    && !known_packages.contains(raw.as_str())
            }
        })
        .map(|raw| {
            format!("[WARN] exclude '{raw}' did not match any recipe or package")
        })
        .collect();

    Ok(warnings)
}

/// Main planning function (read-only).
#[allow(dead_code)] // spec API; exercised by unit tests
pub fn build_plan(
    selected: &[String],
    configs_root: &Path,
    default_target_dir: &Path,
    all_recipes: &HashMap<String, RecipeEntry>,
    _state: &State,
    env: &dyn EnvProvider,
) -> Result<Vec<Action>, PlanError> {
    build_plan_with_packages(
        selected,
        configs_root,
        default_target_dir,
        all_recipes,
        env,
        &[],
        None,
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanResult {
    pub actions: Vec<Action>,
    pub warnings: Vec<String>,
}

/// Planning with package batching. `profile_packages` are merged with recipe packages.
pub fn build_plan_with_packages(
    selected: &[String],
    configs_root: &Path,
    default_target_dir: &Path,
    all_recipes: &HashMap<String, RecipeEntry>,
    env: &dyn EnvProvider,
    profile_packages: &[String],
    pm: Option<&dyn PackageManager>,
) -> Result<Vec<Action>, PlanError> {
    Ok(build_plan_with_exclusions(
        selected,
        configs_root,
        default_target_dir,
        all_recipes,
        env,
        profile_packages,
        pm,
        &Exclusions::default(),
    )?
    .actions)
}

/// Planning with exclusions, returning actions plus `[WARN]` messages.
#[allow(clippy::too_many_arguments)]
pub fn build_plan_with_exclusions(
    selected: &[String],
    configs_root: &Path,
    default_target_dir: &Path,
    all_recipes: &HashMap<String, RecipeEntry>,
    env: &dyn EnvProvider,
    profile_packages: &[String],
    pm: Option<&dyn PackageManager>,
    exclusions: &Exclusions,
) -> Result<PlanResult, PlanError> {
    let active_selected: Vec<String> = selected
        .iter()
        .filter(|r| !exclusions.recipes.contains(*r))
        .cloned()
        .collect();
    let warnings = validate_exclusions(
        &active_selected,
        all_recipes,
        exclusions,
        profile_packages,
    )?;

    let ordered = resolve_order(&active_selected, all_recipes)?;
    let mut actions: Vec<Action> = Vec::new();
    let mut declared_packages: Vec<String> = Vec::new();
    let mut declared_seen: HashSet<String> = HashSet::new();

    for name in &ordered {
        let entry = all_recipes
            .get(name)
            .ok_or_else(|| PlanError::MissingRecipe(name.clone()))?;
        for pkg in &entry.recipe.deps.packages {
            if declared_seen.insert(pkg.clone()) {
                declared_packages.push(pkg.clone());
            }
        }
    }
    for pkg in profile_packages {
        if !exclusions.packages.contains(pkg) && declared_seen.insert(pkg.clone()) {
            declared_packages.push(pkg.clone());
        }
    }

    if let Some(pm) = pm {
        let installed = pm
            .filter_installed(&declared_packages)
            .map_err(|e| PlanError::PackageManager(e.to_string()))?;
        let missing_pkgs: Vec<String> = declared_packages
            .iter()
            .filter(|p| !installed.contains(*p))
            .cloned()
            .collect();
        if !missing_pkgs.is_empty() {
            actions.push(Action::InstallPackages {
                manager: pm.name().to_string(),
                packages: missing_pkgs,
            });
        }
    }

    // Validate [deps].files (aggregate) after package installation planning.
    if let Err(file_errs) = validate_deps_files(&ordered, all_recipes, env) {
        let msg = file_errs
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(PlanError::InvalidPath(format!("deps.files failed: {msg}")));
    }

    for name in &ordered {
        let entry = all_recipes
            .get(name)
            .ok_or_else(|| PlanError::MissingRecipe(name.clone()))?;
        let recipe = &entry.recipe;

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

    Ok(PlanResult { actions, warnings })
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
    use crate::model::{Deps, Recipe};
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

    fn recipe_with_deps(recipes: &[&str]) -> Recipe {
        Recipe {
            deps: Deps {
                recipes: recipes.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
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

    // DEPS.FILES tests

    #[test]
    fn req_01_aggregates_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry(
            "A",
            Recipe {
                deps: Deps {
                    files: vec!["/no/such/file/for/cfgr/test".to_string()],
                    ..Default::default()
                },
                ..Recipe::default()
            },
            root,
        )]);
        all.extend([entry(
            "B",
            Recipe {
                deps: Deps {
                    files: vec!["$UNDEFINED_VAR_FOR_CFGR/file".to_string()],
                    ..Default::default()
                },
                ..Recipe::default()
            },
            root,
        )]);

        let e = env(&[]);
        let errs = validate_deps_files(&["A".to_string(), "B".to_string()], &all, &e).unwrap_err();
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
                deps: Deps {
                    files: vec!["$XDG_CONFIG_HOME/fish/yy.fish".to_string()],
                    ..Default::default()
                },
                ..Recipe::default()
            },
            root,
        )]);

        let e = env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", root.join("config").to_str().unwrap()),
        ]);
        let res = validate_deps_files(&["fish".to_string()], &all, &e);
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

        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "base".to_string(),
            Profile {
                recipes: vec!["fish".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "desktop".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                recipes: vec!["niri".to_string()],
                ..Default::default()
            },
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

        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "a".to_string(),
            Profile {
                recipes: vec!["x".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "b".to_string(),
            Profile {
                extends: vec!["a".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "c".to_string(),
            Profile {
                extends: vec!["a".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "d".to_string(),
            Profile {
                extends: vec!["b".to_string(), "c".to_string()],
                ..Default::default()
            },
        );

        let got = expand_profile("d", &profiles, &all).unwrap();
        assert_eq!(got, vec!["x".to_string()]);
    }

    #[test]
    fn prf_03_profile_cycle() {
        let all: HashMap<String, RecipeEntry> = HashMap::new();
        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "a".to_string(),
            Profile {
                extends: vec!["b".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "b".to_string(),
            Profile {
                extends: vec!["a".to_string()],
                ..Default::default()
            },
        );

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

        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "base".to_string(),
            Profile {
                recipes: vec!["fish".to_string(), "ghost".to_string()],
                ..Default::default()
            },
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

    fn recipe_with_packages(pkgs: &[&str]) -> Recipe {
        Recipe {
            deps: Deps {
                packages: pkgs.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn empty_path_env(tmp: &Path) -> HashMap<String, String> {
        let bin = tmp.join("empty-bin");
        fs::create_dir_all(&bin).unwrap();
        env(&[
            ("HOME", tmp.to_str().unwrap()),
            ("PATH", bin.to_str().unwrap()),
        ])
    }

    #[test]
    fn t53_single_deduped_install_packages_action_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let e = empty_path_env(root);
        let default_target = default_target_dir(&e).unwrap();

        let mut all = HashMap::new();
        for (i, pkgs) in [
            vec!["neovim", "git"],
            vec!["neovim", "ripgrep"],
            vec!["fish"],
            vec!["git", "fd"],
            vec!["tmux"],
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("r{i}");
            let recipe = recipe_with_packages(&pkgs);
            all.extend([entry(&name, recipe, &configs)]);
        }
        let selected: Vec<String> = (0..5).map(|i| format!("r{i}")).collect();
        let profile_packages = vec![
            "neovim".to_string(),
            "niri".to_string(),
            "niri".to_string(),
        ];

        let pm = crate::pkg::testing::MockPackageManager::default();
        let plan = build_plan_with_packages(
            &selected,
            &configs,
            &default_target,
            &all,
            &e,
            &profile_packages,
            Some(&pm),
        )
        .unwrap();

        let installs: Vec<_> = plan
            .iter()
            .filter(|a| matches!(a, Action::InstallPackages { .. }))
            .collect();
        assert_eq!(installs.len(), 1);
        assert!(matches!(plan.first(), Some(Action::InstallPackages { .. })));
        let Action::InstallPackages { packages, .. } = installs[0] else {
            unreachable!()
        };
        assert_eq!(packages.len(), 7);
        let expected: HashSet<String> = [
            "neovim", "git", "ripgrep", "fish", "fd", "tmux", "niri",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
        assert_eq!(packages.iter().cloned().collect::<HashSet<_>>(), expected);
    }

    #[test]
    fn t54_all_packages_installed_no_install_action() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let e = empty_path_env(root);
        let default_target = default_target_dir(&e).unwrap();

        let mut all = HashMap::new();
        all.extend([entry(
            "r",
            recipe_with_packages(&["neovim", "git"]),
            &configs,
        )]);

        let pm = crate::pkg::testing::MockPackageManager {
            installed: ["neovim", "git"]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect(),
            ..Default::default()
        };
        let plan = build_plan_with_packages(
            &["r".to_string()],
            &configs,
            &default_target,
            &all,
            &e,
            &[],
            Some(&pm),
        )
        .unwrap();
        assert!(!plan
            .iter()
            .any(|a| matches!(a, Action::InstallPackages { .. })));
        assert_eq!(pm.filter_calls.borrow().len(), 1);
    }

    fn plan_with_exclusions(
        selected: &[String],
        profile_packages: &[String],
        configs: &Path,
        env: &HashMap<String, String>,
        all: &HashMap<String, RecipeEntry>,
        pm: &crate::pkg::testing::MockPackageManager,
        cli_excludes: &[&str],
    ) -> Result<PlanResult, PlanError> {
        let default_target = default_target_dir(env).unwrap();
        let exclusions = Exclusions::from_cli(
            &cli_excludes
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        );
        build_plan_with_exclusions(
            selected,
            configs,
            &default_target,
            all,
            env,
            profile_packages,
            Some(pm),
            &exclusions,
        )
    }

    fn installed_packages(plan: &[Action]) -> Vec<String> {
        plan.iter()
            .find_map(|a| match a {
                Action::InstallPackages { packages, .. } => Some(packages.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    #[test]
    fn t66_exclude_packages_removes_inherited_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        let e = empty_path_env(root);
        fs::write(
            home.join(".config/niri"),
            "",
        )
        .unwrap();
        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "base".to_string(),
            Profile {
                recipes: vec!["niri".to_string()],
                packages: vec!["firefox".to_string(), "neovim".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "work".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                exclude_packages: vec!["firefox".to_string()],
                ..Default::default()
            },
        );

        let expanded = expand_profile_with_exclusions("work", &profiles, &all, &Exclusions::default())
            .unwrap();
        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &expanded.recipes,
            &expanded.packages,
            &configs,
            &e,
            &all,
            &pm,
            &[],
        )
        .unwrap();
        assert_eq!(installed_packages(&result.actions), vec!["neovim"]);
        assert!(expanded.excluded_packages.contains(&"firefox".to_string()));
    }

    #[test]
    fn t67_exclude_recipes_removes_recipe_and_its_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);
        all.extend([entry(
            "mako",
            recipe_with_packages(&["mako-pkg"]),
            &configs,
        )]);

        let mut profiles: HashMap<String, Profile> = HashMap::new();
        profiles.insert(
            "base".to_string(),
            Profile {
                recipes: vec!["niri".to_string(), "mako".to_string()],
                packages: vec!["neovim".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "desktop".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                exclude_recipes: vec!["mako".to_string()],
                ..Default::default()
            },
        );

        let expanded =
            expand_profile_with_exclusions("desktop", &profiles, &all, &Exclusions::default())
                .unwrap();
        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &expanded.recipes,
            &expanded.packages,
            &configs,
            &e,
            &all,
            &pm,
            &[],
        )
        .unwrap();
        assert!(result.actions.iter().all(|a| match a {
            Action::RunPreHook { recipe, .. }
            | Action::RunPostHook { recipe, .. }
            | Action::Symlink { recipe, .. }
            | Action::Copy { recipe, .. }
            | Action::Skip { recipe, .. }
            | Action::Conflict { recipe, .. } => recipe != "mako",
            _ => true,
        }));
        assert_eq!(installed_packages(&result.actions), vec!["neovim"]);
    }

    #[test]
    fn t68_cli_exclude_filters_recipe_and_same_named_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);
        all.extend([entry(
            "mako",
            recipe_with_packages(&["mako"]),
            &configs,
        )]);

        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &["niri".to_string(), "mako".to_string()],
            &["mako".to_string(), "neovim".to_string()],
            &configs,
            &e,
            &all,
            &pm,
            &["mako"],
        )
        .unwrap();
        assert_eq!(installed_packages(&result.actions), vec!["neovim"]);
        assert!(result.actions.iter().all(|a| match a {
            Action::RunPreHook { recipe, .. }
            | Action::RunPostHook { recipe, .. }
            | Action::Symlink { recipe, .. }
            | Action::Copy { recipe, .. }
            | Action::Skip { recipe, .. }
            | Action::Conflict { recipe, .. } => recipe != "mako",
            _ => true,
        }));
    }

    #[test]
    fn t69_excluding_hard_dependency_fails_on_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("fish", Recipe::default(), &configs)]);
        all.extend([entry("yazi", recipe_with_deps(&["fish"]), &configs)]);

        let pm = crate::pkg::testing::MockPackageManager::default();
        let err = plan_with_exclusions(
            &["yazi".to_string(), "fish".to_string()],
            &[],
            &configs,
            &e,
            &all,
            &pm,
            &["fish"],
        )
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::CannotExclude {
                name: "fish".to_string(),
                required_by: "yazi".to_string()
            }
        );
        assert!(err.to_string().contains("Cannot exclude fish: required by yazi"));

        // Same for a package hard-declared by an active recipe.
        let mut all2 = HashMap::new();
        all2.extend([entry(
            "minvim",
            recipe_with_packages(&["neovim"]),
            &configs,
        )]);
        let err = plan_with_exclusions(
            &["minvim".to_string()],
            &["neovim".to_string()],
            &configs,
            &e,
            &all2,
            &pm,
            &["neovim"],
        )
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::CannotExclude {
                name: "neovim".to_string(),
                required_by: "minvim".to_string()
            }
        );
    }

    #[test]
    fn t70_unknown_exclude_warns_without_failing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);

        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &["niri".to_string()],
            &[],
            &configs,
            &e,
            &all,
            &pm,
            &["unknown"],
        )
        .unwrap();
        assert_eq!(result.warnings.len(), 1);
        assert!(result.warnings[0].starts_with("[WARN]"));
        assert!(result.warnings[0].contains("unknown"));
    }

    #[test]
    fn t75_deps_files_checked_on_plan_with_env_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let mut e = empty_path_env(root);
        e.insert("CFGR_TEST_FILE_DIR".to_string(), home.to_str().unwrap().to_string());

        let mut all = HashMap::new();
        all.extend([entry(
            "niri",
            Recipe {
                deps: Deps {
                    files: vec!["$CFGR_TEST_FILE_DIR/.config/niri".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &configs,
        )]);
        let pm = crate::pkg::testing::MockPackageManager::default();
        assert!(plan_with_exclusions(
            &["niri".to_string()],
            &[],
            &configs,
            &e,
            &all,
            &pm,
            &[],
        )
        .is_ok());

        all.extend([entry(
            "broken",
            Recipe {
                deps: Deps {
                    files: vec!["$CFGR_TEST_FILE_DIR/missing-file".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            &configs,
        )]);
        let err = plan_with_exclusions(
            &["broken".to_string()],
            &[],
            &configs,
            &e,
            &all,
            &pm,
            &[],
        )
        .unwrap_err();
        assert!(err.to_string().contains("deps.files failed"));
        assert!(err.to_string().contains("missing-file"));
    }

    #[test]
    fn t77_cfg_prefixed_exclude_keeps_same_named_package() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);
        all.extend([entry("mako", Recipe::default(), &configs)]);

        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &["niri".to_string(), "mako".to_string()],
            &["mako".to_string()],
            &configs,
            &e,
            &all,
            &pm,
            &["cfg:mako"],
        )
        .unwrap();
        assert_eq!(installed_packages(&result.actions), vec!["mako"]);
        assert!(result.warnings.is_empty());
        assert!(result.actions.iter().all(|a| match a {
            Action::Symlink { recipe, .. } | Action::Copy { recipe, .. } => recipe != "mako",
            _ => true,
        }));
    }

    #[test]
    fn t78_pkg_prefixed_exclude_keeps_same_named_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let home = root.join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config/niri"), "").unwrap();
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("niri", Recipe::default(), &configs)]);
        all.extend([entry("mako", Recipe::default(), &configs)]);

        let pm = crate::pkg::testing::MockPackageManager::default();
        let result = plan_with_exclusions(
            &["niri".to_string(), "mako".to_string()],
            &["mako".to_string()],
            &configs,
            &e,
            &all,
            &pm,
            &["pkg:mako"],
        )
        .unwrap();
        assert!(installed_packages(&result.actions).is_empty());
        assert!(result.warnings.is_empty());
        assert!(result
            .actions
            .iter()
            .any(|a| matches!(a, Action::Symlink { recipe, .. } if recipe == "mako")));
    }

    #[test]
    fn t79_typed_excludes_conflict_with_active_deps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let configs = root.join("configs");
        let e = empty_path_env(root);

        let mut all = HashMap::new();
        all.extend([entry("fish", Recipe::default(), &configs)]);
        all.extend([entry("yazi", recipe_with_deps(&["fish"]), &configs)]);
        let pm = crate::pkg::testing::MockPackageManager::default();

        let err = plan_with_exclusions(
            &["yazi".to_string(), "fish".to_string()],
            &[],
            &configs,
            &e,
            &all,
            &pm,
            &["cfg:fish"],
        )
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::CannotExclude {
                name: "fish".to_string(),
                required_by: "yazi".to_string()
            }
        );

        let mut all2 = HashMap::new();
        all2.extend([entry(
            "minvim",
            recipe_with_packages(&["neovim"]),
            &configs,
        )]);
        let err = plan_with_exclusions(
            &["minvim".to_string()],
            &[],
            &configs,
            &e,
            &all2,
            &pm,
            &["pkg:neovim"],
        )
        .unwrap_err();
        assert_eq!(
            err,
            PlanError::CannotExclude {
                name: "neovim".to_string(),
                required_by: "minvim".to_string()
            }
        );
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
