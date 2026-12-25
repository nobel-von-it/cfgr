use crate::hooks;
use crate::model::{LinkMode, PackageSource};
use crate::pkg::PackageManager;
use crate::planner::{Action, ConflictKind, ResolvedHook};
use crate::state::{InstalledEntry, State};
use std::collections::HashSet;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    BackupAndReplace,
    Overwrite,
    Skip,
    Abort,
}

pub trait ConflictResolver {
    fn resolve(&self, action: &Action) -> Result<ConflictResolution, ExecError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct InteractiveResolver;

impl ConflictResolver for InteractiveResolver {
    fn resolve(&self, action: &Action) -> Result<ConflictResolution, ExecError> {
        if !io::stdin().is_terminal() {
            return Err(ExecError::NonInteractiveConflict(conflict_dst(action)));
        }

        let Action::Conflict {
            recipe,
            src,
            dst,
            kind,
            ..
        } = action
        else {
            return Err(ExecError::Internal(
                "resolver called with non-conflict action".to_string(),
            ));
        };

        let options = vec![
            "Backup and replace".to_string(),
            "Overwrite".to_string(),
            "Skip".to_string(),
            "Abort".to_string(),
        ];
        let prompt = format!(
            "[{recipe}] conflict at {} ({}). Source: {}. Choose action",
            dst.display(),
            describe_conflict(kind),
            src.display()
        );

        let choice = inquirers::widgets::Select::new(prompt, options)
            .prompt()
            .map_err(|e| ExecError::Prompt(e.to_string()))?;

        Ok(match choice.as_str() {
            "Backup and replace" => ConflictResolution::BackupAndReplace,
            "Overwrite" => ConflictResolution::Overwrite,
            "Skip" => ConflictResolution::Skip,
            "Abort" => ConflictResolution::Abort,
            _ => return Err(ExecError::Prompt("unknown selection".to_string())),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Conflict at {0} requires interactive resolution, but no TTY is available")]
    NonInteractiveConflict(PathBuf),
    #[error("Prompt error: {0}")]
    Prompt(String),
    #[error("Operation aborted by user")]
    Aborted,
    #[error(
        "Recipe '{0}' is not reversible (contains shell hooks); use --force to remove managed files only"
    )]
    NotReversible(String),
    #[error("Recipe '{0}' is not installed")]
    NotInstalled(String),
    #[error("Hook failed: {0}")]
    Hook(String),
    #[error("Package manager error: {0}")]
    PackageManager(String),
    #[error("Package setup failed for '{name}' at command '{command}': {status}")]
    PackageSetup {
        name: String,
        command: String,
        status: String,
    },
    #[error("Internal executor error: {0}")]
    Internal(String),
}

#[allow(dead_code)] // spec API; exercised by unit tests
pub fn execute_plan(
    plan: &[Action],
    state: &mut State,
    backup_root: &Path,
    resolver: &dyn ConflictResolver,
) -> Result<(), ExecError> {
    execute_plan_with_packages(plan, state, backup_root, resolver, None)
}

pub fn execute_plan_with_packages(
    plan: &[Action],
    state: &mut State,
    backup_root: &Path,
    resolver: &dyn ConflictResolver,
    pm: Option<&dyn PackageManager>,
) -> Result<(), ExecError> {
    let snapshot = state.clone();
    let result = execute_plan_inner(plan, state, backup_root, resolver, pm);
    if result.is_err() {
        *state = snapshot;
    }
    result
}

fn execute_plan_inner(
    plan: &[Action],
    state: &mut State,
    backup_root: &Path,
    resolver: &dyn ConflictResolver,
    pm: Option<&dyn PackageManager>,
) -> Result<(), ExecError> {
    for action in plan {
        match action {
            Action::InstallSystemPackages { packages, .. } => {
                let pm = pm.ok_or_else(|| {
                    ExecError::Internal("no package manager available to install packages".into())
                })?;
                pm.install(packages)
                    .map_err(|e| ExecError::PackageManager(e.to_string()))?;
                state.mark_packages_owned(packages, PackageSource::System);
            }
            Action::RunPackageSetup { name, commands } => {
                for command in commands {
                    let status = Command::new("sh")
                        .arg("-lc")
                        .arg(command)
                        .stdin(Stdio::inherit())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit())
                        .status()
                        .map_err(|source| ExecError::Io {
                            path: PathBuf::from(command),
                            source,
                        })?;
                    if !status.success() {
                        return Err(ExecError::PackageSetup {
                            name: name.clone(),
                            command: command.clone(),
                            status: status.to_string(),
                        });
                    }
                }
                state.mark_setup_done(name);
            }
            Action::InstallCargo { name, url, .. } => {
                let status = Command::new("cargo")
                    .args(["install", "--git", url.as_str()])
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .map_err(|source| ExecError::Io {
                        path: PathBuf::from("cargo"),
                        source,
                    })?;
                if !status.success() {
                    return Err(ExecError::PackageManager(format!(
                        "cargo install --git {url} failed: {status}"
                    )));
                }
                state.mark_packages_owned(std::slice::from_ref(name), PackageSource::Cargo);
            }
            Action::InstallGit {
                name,
                url,
                build,
                bin,
                cache_dir,
            } => {
                if !cache_dir.exists() {
                    if let Some(parent) = cache_dir.parent() {
                        fs::create_dir_all(parent).map_err(|source| ExecError::Io {
                            path: parent.to_path_buf(),
                            source,
                        })?;
                    }
                    let status = Command::new("git")
                        .args(["clone", url.as_str()])
                        .arg(cache_dir)
                        .stdin(Stdio::inherit())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit())
                        .status()
                        .map_err(|source| ExecError::Io {
                            path: PathBuf::from("git"),
                            source,
                        })?;
                    if !status.success() {
                        return Err(ExecError::PackageManager(format!(
                            "git clone {url} failed: {status}"
                        )));
                    }
                }
                let status = Command::new("sh")
                    .arg("-lc")
                    .arg(build)
                    .current_dir(cache_dir)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .map_err(|source| ExecError::Io {
                        path: cache_dir.clone(),
                        source,
                    })?;
                if !status.success() {
                    return Err(ExecError::PackageManager(format!(
                        "build command failed for {name}: {status}"
                    )));
                }
                let candidates = [
                    cache_dir.join(bin),
                    cache_dir.join("target/release").join(bin),
                    cache_dir.join("target/debug").join(bin),
                ];
                if !candidates.iter().any(|p| p.is_file()) {
                    return Err(ExecError::Internal(format!(
                        "binary '{bin}' for package '{name}' was not produced in {}",
                        cache_dir.display()
                    )));
                }
                state.mark_packages_owned(std::slice::from_ref(name), PackageSource::Git);
            }
            Action::RunPreHook { recipe, hook } | Action::RunPostHook { recipe, hook } => {
                ensure_recipe_state(state, recipe);
                if matches!(hook, ResolvedHook::Shell { .. })
                    && let Some(installed) = state.installed.get_mut(recipe)
                {
                    installed.reversible = false;
                }
                hooks::run_hook(hook)
                    .map(|_| ())
                    .map_err(|e| ExecError::Hook(e.to_string()))?;
            }
            Action::Skip { .. } => {}
            Action::Symlink { recipe, src, dst } => {
                apply_link(recipe, src, dst, LinkMode::Symlink, None, state)?;
            }
            Action::Copy { recipe, src, dst } => {
                apply_link(recipe, src, dst, LinkMode::Copy, None, state)?;
            }
            Action::Conflict {
                recipe,
                src,
                dst,
                mode,
                ..
            } => match resolver.resolve(action)? {
                ConflictResolution::Skip => {}
                ConflictResolution::Abort => return Err(ExecError::Aborted),
                ConflictResolution::Overwrite => {
                    remove_existing(dst)?;
                    apply_link(recipe, src, dst, *mode, None, state)?;
                }
                ConflictResolution::BackupAndReplace => {
                    let backup = backup_existing(dst, backup_root, recipe)?;
                    remove_existing(dst)?;
                    apply_link(recipe, src, dst, *mode, Some(backup), state)?;
                }
            },
        }
    }
    Ok(())
}

#[allow(dead_code)] // spec API; exercised by unit tests
pub fn remove_recipes(names: &[String], state: &mut State, force: bool) -> Result<(), ExecError> {
    remove_recipes_with_packages(names, state, force, false, None)
}

/// Removes recipes and optionally purges owned, unreferenced packages.
/// Normal `remove` (`purge_packages = false`) never touches system packages.
pub fn remove_recipes_with_packages(
    names: &[String],
    state: &mut State,
    force: bool,
    purge_packages: bool,
    pm: Option<&dyn PackageManager>,
) -> Result<(), ExecError> {
    let snapshot = state.clone();
    let result = remove_recipes_inner(names, state, force, purge_packages, pm);
    if result.is_err() {
        *state = snapshot;
    }
    result
}

fn remove_recipes_inner(
    names: &[String],
    state: &mut State,
    force: bool,
    purge_packages: bool,
    pm: Option<&dyn PackageManager>,
) -> Result<(), ExecError> {
    // Validate everything up front to avoid partial removal.
    for name in names {
        let installed = state
            .installed
            .get(name)
            .ok_or_else(|| ExecError::NotInstalled(name.clone()))?;
        if !installed.reversible && !force {
            return Err(ExecError::NotReversible(name.clone()));
        }
    }

    let mut purge_candidates: Vec<String> = Vec::new();

    for name in names {
        let installed = state
            .installed
            .get(name)
            .cloned()
            .ok_or_else(|| ExecError::NotInstalled(name.clone()))?;

        state.installed.remove(name);

        if purge_packages {
            let refcounts = state.refcounts();
            for pkg in &installed.packages {
                let unreferenced = refcounts.get(pkg).copied().unwrap_or(0) == 0;
                let owned = state
                    .managed_packages
                    .get(pkg)
                    .map(|m| m.owned)
                    .unwrap_or(false);
                if unreferenced && owned && !purge_candidates.contains(pkg) {
                    purge_candidates.push(pkg.clone());
                }
            }
        }

        for entry in installed.entries.iter().rev() {
            remove_managed_entry(entry)?;
        }
        for entry in &installed.entries {
            if let Some(backup) = &entry.backup {
                restore_backup(backup, &entry.dst)?;
            }
        }
    }

    let mut system_candidates: Vec<String> = Vec::new();
    for pkg in &purge_candidates {
        let source = state
            .managed_packages
            .get(pkg)
            .map(|m| m.source)
            .unwrap_or(PackageSource::System);
        if source == PackageSource::System {
            system_candidates.push(pkg.clone());
        } else {
            println!(
                "[WARN] package '{pkg}' was installed via {}, not the system package manager; skipping purge",
                match source {
                    PackageSource::System => "system",
                    PackageSource::Cargo => "cargo",
                    PackageSource::Git => "git",
                }
            );
            state.managed_packages.remove(pkg);
        }
    }
    if !system_candidates.is_empty() {
        let pm = pm.ok_or_else(|| {
            ExecError::Internal("package manager required for --purge-packages".into())
        })?;
        pm.remove(&system_candidates)
            .map_err(|e| ExecError::PackageManager(e.to_string()))?;
        for pkg in &system_candidates {
            state.managed_packages.remove(pkg);
        }
    }

    state.sync_managed_packages(&HashSet::new(), &std::collections::HashMap::new());
    Ok(())
}

fn ensure_recipe_state(state: &mut State, recipe: &str) {
    state.installed.entry(recipe.to_string()).or_default();
}

pub fn mark_recipe_reversibility(state: &mut State, recipe: &str, reversible: bool) {
    let installed = state.installed.entry(recipe.to_string()).or_default();
    installed.reversible = reversible;
}

fn apply_link(
    recipe: &str,
    src: &Path,
    dst: &Path,
    mode: LinkMode,
    backup: Option<PathBuf>,
    state: &mut State,
) -> Result<(), ExecError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| ExecError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    match mode {
        LinkMode::Symlink => {
            if is_correct_symlink(src, dst) {
                record_entry(state, recipe, src, dst, mode, backup);
                return Ok(());
            }
            if path_exists_no_follow(dst) {
                return Err(ExecError::Internal(format!(
                    "destination exists unexpectedly: {}",
                    dst.display()
                )));
            }
            unix_symlink(src, dst)?;
        }
        LinkMode::Copy => {
            if path_exists_no_follow(dst) {
                return Err(ExecError::Internal(format!(
                    "destination exists unexpectedly: {}",
                    dst.display()
                )));
            }
            copy_path(src, dst)?;
        }
    }

    record_entry(state, recipe, src, dst, mode, backup);
    Ok(())
}

fn record_entry(
    state: &mut State,
    recipe: &str,
    src: &Path,
    dst: &Path,
    mode: LinkMode,
    backup: Option<PathBuf>,
) {
    let installed = state.installed.entry(recipe.to_string()).or_default();

    if let Some(existing) = installed.entries.iter_mut().find(|e| e.dst == dst) {
        existing.src = src.to_path_buf();
        existing.mode = mode;
        if backup.is_some() {
            existing.backup = backup;
        }
        return;
    }

    installed.entries.push(InstalledEntry {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        mode,
        backup,
    });
}

fn remove_managed_entry(entry: &InstalledEntry) -> Result<(), ExecError> {
    let dst = &entry.dst;
    let meta = match fs::symlink_metadata(dst) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ExecError::Io {
                path: dst.clone(),
                source,
            });
        }
    };

    let ft = meta.file_type();
    if ft.is_symlink() || ft.is_file() {
        fs::remove_file(dst).map_err(|source| ExecError::Io {
            path: dst.clone(),
            source,
        })?;
        return Ok(());
    }
    if ft.is_dir() {
        if entry.mode == LinkMode::Copy {
            fs::remove_dir_all(dst).map_err(|source| ExecError::Io {
                path: dst.clone(),
                source,
            })?;
            return Ok(());
        }
        return Err(ExecError::Internal(format!(
            "refusing to remove real directory for non-copy entry: {}",
            dst.display()
        )));
    }
    Ok(())
}

fn restore_backup(backup: &Path, dst: &Path) -> Result<(), ExecError> {
    if !path_exists_no_follow(backup) {
        return Err(ExecError::Internal(format!(
            "backup missing for restore: {}",
            backup.display()
        )));
    }
    if path_exists_no_follow(dst) {
        remove_existing(dst)?;
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| ExecError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::rename(backup, dst).map_err(|source| ExecError::Io {
        path: dst.to_path_buf(),
        source,
    })
}

fn backup_existing(dst: &Path, backup_root: &Path, recipe: &str) -> Result<PathBuf, ExecError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let safe_name = dst
        .to_string_lossy()
        .replace('/', "_")
        .trim_start_matches('_')
        .to_string();
    let backup_dir = backup_root.join(recipe);
    fs::create_dir_all(&backup_dir).map_err(|source| ExecError::Io {
        path: backup_dir.clone(),
        source,
    })?;
    let backup_path = backup_dir.join(format!("{stamp}_{safe_name}"));
    fs::rename(dst, &backup_path).map_err(|source| ExecError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    Ok(backup_path)
}

fn remove_existing(path: &Path) -> Result<(), ExecError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ExecError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let ft = meta.file_type();
    if ft.is_dir() && !ft.is_symlink() {
        fs::remove_dir_all(path).map_err(|source| ExecError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    } else {
        fs::remove_file(path).map_err(|source| ExecError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn copy_path(src: &Path, dst: &Path) -> Result<(), ExecError> {
    let meta = fs::symlink_metadata(src).map_err(|source| ExecError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    let ft = meta.file_type();
    if ft.is_dir() {
        copy_dir_recursive(src, dst)
    } else if ft.is_file() {
        fs::copy(src, dst)
            .map(|_| ())
            .map_err(|source| ExecError::Io {
                path: dst.to_path_buf(),
                source,
            })
    } else if ft.is_symlink() {
        let target = fs::read_link(src).map_err(|source| ExecError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        unix_symlink(&target, dst)
    } else {
        Err(ExecError::Internal(format!(
            "unsupported source file type: {}",
            src.display()
        )))
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), ExecError> {
    fs::create_dir_all(dst).map_err(|source| ExecError::Io {
        path: dst.to_path_buf(),
        source,
    })?;
    for entry in fs::read_dir(src).map_err(|source| ExecError::Io {
        path: src.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| ExecError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        copy_path(&child_src, &child_dst)?;
    }
    Ok(())
}

#[cfg(unix)]
fn unix_symlink(src: &Path, dst: &Path) -> Result<(), ExecError> {
    std::os::unix::fs::symlink(src, dst).map_err(|source| ExecError::Io {
        path: dst.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn unix_symlink(_src: &Path, dst: &Path) -> Result<(), ExecError> {
    Err(ExecError::Internal(format!(
        "symlinks are not supported on this platform: {}",
        dst.display()
    )))
}

fn is_correct_symlink(src: &Path, dst: &Path) -> bool {
    let meta = match fs::symlink_metadata(dst) {
        Ok(m) => m,
        Err(_) => return false,
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let target = match fs::read_link(dst) {
        Ok(t) => t,
        Err(_) => return false,
    };
    let resolved = if target.is_absolute() {
        target
    } else {
        dst.parent().unwrap_or_else(|| Path::new("")).join(target)
    };
    paths_equivalent(&resolved, src)
}

fn path_exists_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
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

fn describe_conflict(kind: &ConflictKind) -> String {
    match kind {
        ConflictKind::OwnedByOtherRecipe(name) => format!("owned by other recipe: {name}"),
        ConflictKind::ForeignSymlink(p) => format!("foreign symlink -> {}", p.display()),
        ConflictKind::RealFileOrDir => "real file or directory".to_string(),
        ConflictKind::BrokenSymlink(p) => format!("broken symlink -> {}", p.display()),
    }
}

fn conflict_dst(action: &Action) -> PathBuf {
    match action {
        Action::Conflict { dst, .. } => dst.clone(),
        _ => PathBuf::from("<unknown>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::Action;
    use crate::state::InstalledRecipe;

    struct FixedResolver(ConflictResolution);
    impl ConflictResolver for FixedResolver {
        fn resolve(&self, _action: &Action) -> Result<ConflictResolution, ExecError> {
            Ok(self.0)
        }
    }

    fn base_state() -> State {
        State::default()
    }

    #[test]
    fn exe_01_autocreate_parent_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "hi").unwrap();
        let dst = tmp.path().join("home/a/b/c/conf");
        let mut state = base_state();
        let plan = vec![Action::Symlink {
            recipe: "r".to_string(),
            src: src.clone(),
            dst: dst.clone(),
        }];
        execute_plan(
            &plan,
            &mut state,
            &tmp.path().join("backup"),
            &FixedResolver(ConflictResolution::Abort),
        )
        .unwrap();
        assert!(dst.is_symlink());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "hi");
        let installed = state.installed.get("r").unwrap();
        assert_eq!(installed.entries.len(), 1);
        assert_eq!(installed.entries[0].dst, dst);
    }

    #[test]
    fn exe_02_copy_file_and_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src_file = tmp.path().join("src/file.txt");
        fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        fs::write(&src_file, "file").unwrap();
        let src_dir = tmp.path().join("src/dir");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("a.txt"), "A").unwrap();
        let dst_file = tmp.path().join("home/file.txt");
        let dst_dir = tmp.path().join("home/dir");
        let mut state = base_state();
        let plan = vec![
            Action::Copy {
                recipe: "r".to_string(),
                src: src_file.clone(),
                dst: dst_file.clone(),
            },
            Action::Copy {
                recipe: "r".to_string(),
                src: src_dir.clone(),
                dst: dst_dir.clone(),
            },
        ];
        execute_plan(
            &plan,
            &mut state,
            &tmp.path().join("backup"),
            &FixedResolver(ConflictResolution::Abort),
        )
        .unwrap();
        assert!(dst_file.is_file());
        assert!(
            !fs::symlink_metadata(&dst_file)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "file");
        assert!(dst_dir.is_dir());
        assert_eq!(fs::read_to_string(dst_dir.join("a.txt")).unwrap(), "A");
    }

    #[test]
    fn exe_03_conflict_backup_and_replace() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "new").unwrap();
        let dst = tmp.path().join("home/conf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "old").unwrap();
        let mut state = base_state();
        let plan = vec![Action::Conflict {
            recipe: "r".to_string(),
            src: src.clone(),
            dst: dst.clone(),
            mode: LinkMode::Symlink,
            kind: ConflictKind::RealFileOrDir,
        }];
        let backup_root = tmp.path().join("backup");
        execute_plan(
            &plan,
            &mut state,
            &backup_root,
            &FixedResolver(ConflictResolution::BackupAndReplace),
        )
        .unwrap();
        assert!(dst.is_symlink());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
        let entry = &state.installed.get("r").unwrap().entries[0];
        let backup = entry.backup.as_ref().unwrap();
        assert!(backup.exists());
        assert_eq!(fs::read_to_string(backup).unwrap(), "old");
    }

    #[test]
    fn exe_04_conflict_skip() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "new").unwrap();
        let dst = tmp.path().join("home/conf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "old").unwrap();
        let mut state = base_state();
        let plan = vec![Action::Conflict {
            recipe: "r".to_string(),
            src,
            dst: dst.clone(),
            mode: LinkMode::Symlink,
            kind: ConflictKind::RealFileOrDir,
        }];
        execute_plan(
            &plan,
            &mut state,
            &tmp.path().join("backup"),
            &FixedResolver(ConflictResolution::Skip),
        )
        .unwrap();
        assert!(dst.is_file());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
        assert!(!state.installed.contains_key("r"));
    }

    #[test]
    fn exe_05_conflict_abort() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "new").unwrap();
        let dst = tmp.path().join("home/conf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "old").unwrap();
        let mut state = base_state();
        let plan = vec![Action::Conflict {
            recipe: "r".to_string(),
            src,
            dst: dst.clone(),
            mode: LinkMode::Symlink,
            kind: ConflictKind::RealFileOrDir,
        }];
        let err = execute_plan(
            &plan,
            &mut state,
            &tmp.path().join("backup"),
            &FixedResolver(ConflictResolution::Abort),
        )
        .unwrap_err();
        match err {
            ExecError::Aborted => {}
            other => panic!("expected Aborted, got {other:?}"),
        }
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
    }

    #[test]
    fn exe_06_remove_restores_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "new").unwrap();
        let dst = tmp.path().join("home/conf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, "old").unwrap();
        let mut state = base_state();
        let plan = vec![Action::Conflict {
            recipe: "r".to_string(),
            src: src.clone(),
            dst: dst.clone(),
            mode: LinkMode::Symlink,
            kind: ConflictKind::RealFileOrDir,
        }];
        execute_plan(
            &plan,
            &mut state,
            &tmp.path().join("backup"),
            &FixedResolver(ConflictResolution::BackupAndReplace),
        )
        .unwrap();
        remove_recipes(&["r".to_string()], &mut state, false).unwrap();
        assert!(dst.is_file());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
        assert!(!state.installed.contains_key("r"));
    }

    #[test]
    fn exe_07_remove_not_reversible_without_force() {
        let mut state = base_state();
        state.installed.insert(
            "r".to_string(),
            InstalledRecipe {
                reversible: false,
                ..Default::default()
            },
        );
        let err = remove_recipes(&["r".to_string()], &mut state, false).unwrap_err();
        match err {
            ExecError::NotReversible(name) => assert_eq!(name, "r"),
            other => panic!("expected NotReversible, got {other:?}"),
        }
        assert!(state.installed.contains_key("r"));
    }

    #[test]
    fn exe_08_remove_not_reversible_with_force() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/conf");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "new").unwrap();
        let dst = tmp.path().join("home/conf");
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        unix_symlink(&src, &dst).unwrap();
        let mut state = base_state();
        state.installed.insert(
            "r".to_string(),
            InstalledRecipe {
                reversible: false,
                entries: vec![InstalledEntry {
                    src,
                    dst: dst.clone(),
                    mode: LinkMode::Symlink,
                    backup: None,
                }],
                ..Default::default()
            },
        );
        remove_recipes(&["r".to_string()], &mut state, true).unwrap();
        assert!(!path_exists_no_follow(&dst));
        assert!(!state.installed.contains_key("r"));
    }

    #[test]
    fn t61_purge_packages_respects_refcount_and_ownership() {
        let mut state = State::default();
        state.set_recipe_packages("minvim", &["neovim".to_string()]);
        state.set_recipe_packages("litex", &["neovim".to_string()]);
        state.sync_managed_packages(
            &["neovim".to_string()].into_iter().collect(),
            &std::collections::HashMap::new(),
        );
        let pm = crate::pkg::testing::MockPackageManager::default();

        // Normal remove never touches packages.
        remove_recipes(&["minvim".to_string()], &mut state, false).unwrap();
        assert!(pm.remove_calls.borrow().is_empty());
        assert_eq!(state.managed_packages["neovim"].refcount, 1);

        // Restore minvim to test refcount decrement with explicit purge.
        state.set_recipe_packages("minvim", &["neovim".to_string()]);
        state.sync_managed_packages(&HashSet::new(), &std::collections::HashMap::new());
        assert_eq!(state.managed_packages["neovim"].refcount, 2);

        remove_recipes_with_packages(&["minvim".to_string()], &mut state, false, true, Some(&pm))
            .unwrap();
        assert!(pm.remove_calls.borrow().is_empty());
        assert_eq!(state.managed_packages["neovim"].refcount, 1);

        remove_recipes_with_packages(&["litex".to_string()], &mut state, false, true, Some(&pm))
            .unwrap();
        assert_eq!(*pm.remove_calls.borrow(), vec![vec!["neovim".to_string()]]);
        assert!(!state.managed_packages.contains_key("neovim"));
    }

    #[test]
    fn t60_preinstalled_package_is_ignored_by_purge() {
        let mut state = State::default();
        state.set_recipe_packages("niri", &["niri".to_string()]);
        // Not installed by cfgr => owned = false.
        state.sync_managed_packages(&HashSet::new(), &std::collections::HashMap::new());
        let pm = crate::pkg::testing::MockPackageManager::default();

        remove_recipes_with_packages(&["niri".to_string()], &mut state, false, true, Some(&pm))
            .unwrap();
        assert!(pm.remove_calls.borrow().is_empty());
        assert!(!state.managed_packages.contains_key("niri"));
    }

    #[test]
    fn t89_purge_skips_cargo_and_git_packages() {
        let mut state = State::default();
        state.set_recipe_packages(
            "r",
            &[
                "cargo-tool".to_string(),
                "git-tool".to_string(),
                "sys-tool".to_string(),
            ],
        );
        let installed_by_cfgr: HashSet<String> = [
            "cargo-tool".to_string(),
            "git-tool".to_string(),
            "sys-tool".to_string(),
        ]
        .into_iter()
        .collect();
        let mut sources = std::collections::HashMap::new();
        sources.insert("cargo-tool".to_string(), PackageSource::Cargo);
        sources.insert("git-tool".to_string(), PackageSource::Git);
        sources.insert("sys-tool".to_string(), PackageSource::System);
        state.sync_managed_packages(&installed_by_cfgr, &sources);
        let pm = crate::pkg::testing::MockPackageManager::default();

        remove_recipes_with_packages(&["r".to_string()], &mut state, false, true, Some(&pm))
            .unwrap();
        assert_eq!(
            *pm.remove_calls.borrow(),
            vec![vec!["sys-tool".to_string()]]
        );
        assert!(!state.managed_packages.contains_key("cargo-tool"));
        assert!(!state.managed_packages.contains_key("git-tool"));
        assert!(!state.managed_packages.contains_key("sys-tool"));
    }

    #[test]
    fn setup_action_stops_on_first_failure_and_does_not_mark_done() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("second-ran");
        let plan = vec![Action::RunPackageSetup {
            name: "rustup".to_string(),
            commands: vec!["exit 3".to_string(), format!("touch {}", marker.display())],
        }];
        let mut state = State::default();
        let err = execute_plan_with_packages(
            &plan,
            &mut state,
            &tmp.path().join("backups"),
            &FixedResolver(ConflictResolution::Abort),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ExecError::PackageSetup { .. }));
        assert!(!marker.exists());
        assert!(!state.is_setup_done("rustup"));
    }
}
