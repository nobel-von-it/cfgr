use crate::env::{EnvError, EnvProvider, expand_path};
use crate::model::{Hook, Recipe};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedHook {
    GitClone {
        repo: String,
        dst: PathBuf,
        update: bool,
    },
    EnsureDir {
        path: PathBuf,
    },
    Chmod {
        path: PathBuf,
        mode: String,
    },
    SystemdEnable {
        unit: String,
        user: bool,
    },
    Shell {
        cmd: String,
        cwd: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookOutcome {
    Applied,
    Skipped(String),
}

#[derive(Debug, thiserror::Error)]
#[allow(dead_code)] // Some variants reserved for richer hook diagnostics.
pub enum HookError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Invalid chmod mode '{mode}': {reason}")]
    InvalidChmodMode { mode: String, reason: String },
    #[error("Command '{program}' failed to start: {source}")]
    CommandStart {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("Command '{program}' exited with {status}")]
    CommandStatus { program: String, status: String },
    #[error("Command '{program}' produced non-utf8 output")]
    CommandOutputUtf8 { program: String },
    #[error("Git clone destination exists but is not a directory: {path}")]
    GitCloneDstNotDir { path: PathBuf },
}

pub fn resolve_hook(
    hook: &Hook,
    recipe_dir: &Path,
    env: &dyn EnvProvider,
) -> Result<ResolvedHook, EnvError> {
    match hook {
        Hook::GitClone { repo, dst, update } => Ok(ResolvedHook::GitClone {
            repo: repo.clone(),
            dst: expand_path(dst, env)?,
            update: *update,
        }),
        Hook::EnsureDir { path } => Ok(ResolvedHook::EnsureDir {
            path: expand_path(path, env)?,
        }),
        Hook::Chmod { path, mode } => Ok(ResolvedHook::Chmod {
            path: expand_path(path, env)?,
            mode: mode.clone(),
        }),
        Hook::SystemdEnable { unit, user } => Ok(ResolvedHook::SystemdEnable {
            unit: unit.clone(),
            user: *user,
        }),
        Hook::Shell { cmd, cwd } => {
            let cwd = match cwd {
                Some(c) => expand_path(c, env)?,
                None => recipe_dir.to_path_buf(),
            };
            Ok(ResolvedHook::Shell {
                cmd: cmd.clone(),
                cwd,
            })
        }
    }
}

pub fn run_hook(hook: &ResolvedHook) -> Result<HookOutcome, HookError> {
    match hook {
        ResolvedHook::EnsureDir { path } => {
            fs::create_dir_all(path).map_err(|source| HookError::Io {
                path: path.clone(),
                source,
            })?;
            Ok(HookOutcome::Applied)
        }
        ResolvedHook::Chmod { path, mode } => {
            let mode_bits = parse_mode(mode)?;
            chmod_path(path, mode_bits)?;
            Ok(HookOutcome::Applied)
        }
        ResolvedHook::GitClone { repo, dst, update } => run_git_clone(repo, dst, *update),
        ResolvedHook::SystemdEnable { unit, user } => run_systemd_enable(unit, *user),
        ResolvedHook::Shell { cmd, cwd } => run_shell(cmd, cwd),
    }
}

pub fn is_recipe_reversible(recipe: &Recipe) -> bool {
    !recipe
        .prehook
        .iter()
        .any(|h| matches!(h, Hook::Shell { .. }))
        && !recipe
            .posthook
            .iter()
            .any(|h| matches!(h, Hook::Shell { .. }))
}

fn parse_mode(mode: &str) -> Result<u32, HookError> {
    if mode.len() != 3 || !mode.chars().all(|c| matches!(c, '0'..='7')) {
        return Err(HookError::InvalidChmodMode {
            mode: mode.to_string(),
            reason: "expected 3-digit octal mode like 755".to_string(),
        });
    }
    u32::from_str_radix(mode, 8).map_err(|e| HookError::InvalidChmodMode {
        mode: mode.to_string(),
        reason: e.to_string(),
    })
}

#[cfg(unix)]
fn chmod_path(path: &Path, mode: u32) -> Result<(), HookError> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::metadata(path).map_err(|source| HookError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut perms = metadata.permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).map_err(|source| HookError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(not(unix))]
fn chmod_path(_path: &Path, _mode: u32) -> Result<(), HookError> {
    Err(HookError::InvalidChmodMode {
        mode: format!("{_mode:o}"),
        reason: "chmod is only supported on unix".to_string(),
    })
}

fn run_git_clone(repo: &str, dst: &Path, update: bool) -> Result<HookOutcome, HookError> {
    if dst.exists() {
        if !dst.is_dir() {
            return Err(HookError::GitCloneDstNotDir {
                path: dst.to_path_buf(),
            });
        }
        if !update {
            return Ok(HookOutcome::Skipped(format!(
                "destination already exists: {}",
                dst.display()
            )));
        }
        // update=true: pull ff-only (best effort idempotent update)
        let status = Command::new("git")
            .args(["-C"])
            .arg(dst)
            .args(["pull", "--ff-only"])
            .status()
            .map_err(|source| HookError::CommandStart {
                program: "git".to_string(),
                source,
            })?;
        if !status.success() {
            return Err(HookError::CommandStatus {
                program: "git pull --ff-only".to_string(),
                status: status.to_string(),
            });
        }
        return Ok(HookOutcome::Applied);
    }

    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| HookError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let status = Command::new("git")
        .arg("clone")
        .arg(repo)
        .arg(dst)
        .status()
        .map_err(|source| HookError::CommandStart {
            program: "git".to_string(),
            source,
        })?;
    if !status.success() {
        return Err(HookError::CommandStatus {
            program: "git clone".to_string(),
            status: status.to_string(),
        });
    }
    Ok(HookOutcome::Applied)
}

fn run_systemd_enable(unit: &str, user: bool) -> Result<HookOutcome, HookError> {
    // Idempotent-ish: check if already enabled; if enabled, still ensure started with --now
    // by using enable --now (safe to re-run). We keep it simple and deterministic.
    let mut cmd = Command::new("systemctl");
    if user {
        cmd.arg("--user");
    }
    cmd.args(["enable", "--now", unit]);
    let status = cmd.status().map_err(|source| HookError::CommandStart {
        program: "systemctl".to_string(),
        source,
    })?;
    if !status.success() {
        return Err(HookError::CommandStatus {
            program: "systemctl enable --now".to_string(),
            status: status.to_string(),
        });
    }
    Ok(HookOutcome::Applied)
}

fn run_shell(cmd: &str, cwd: &Path) -> Result<HookOutcome, HookError> {
    let status = Command::new("sh")
        .arg("-lc")
        .arg(cmd)
        .current_dir(cwd)
        .status()
        .map_err(|source| HookError::CommandStart {
            program: "sh".to_string(),
            source,
        })?;
    if !status.success() {
        return Err(HookError::CommandStatus {
            program: "sh -lc".to_string(),
            status: status.to_string(),
        });
    }
    Ok(HookOutcome::Applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Requires;
    use std::os::unix::fs::PermissionsExt;

    fn env(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn hok_01_ensure_dir_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("a/b/c");
        let hook = ResolvedHook::EnsureDir { path: dir.clone() };

        let r1 = run_hook(&hook).unwrap();
        let r2 = run_hook(&hook).unwrap();
        assert!(matches!(r1, HookOutcome::Applied));
        assert!(matches!(r2, HookOutcome::Applied));
        assert!(dir.is_dir());
    }

    #[test]
    fn hok_02_chmod_sets_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("script.sh");
        fs::write(&file, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        let hook = ResolvedHook::Chmod {
            path: file.clone(),
            mode: "755".to_string(),
        };
        run_hook(&hook).unwrap();

        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn hok_03_git_clone_existing_dir_update_false_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("repo");
        fs::create_dir_all(&dst).unwrap(); // pre-existing

        let hook = ResolvedHook::GitClone {
            repo: "https://example.invalid/repo.git".to_string(),
            dst: dst.clone(),
            update: false,
        };
        let out = run_hook(&hook).unwrap();
        match out {
            HookOutcome::Skipped(_) => {}
            other => panic!("expected Skipped, got {other:?}"),
        }
        assert!(dst.is_dir());
    }

    #[test]
    fn hok_04_shell_default_cwd_runs_in_recipe_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let recipe_dir = tmp.path().join("recipe");
        fs::create_dir_all(&recipe_dir).unwrap();
        let out_file = tmp.path().join("pwd.txt");

        let hook = Hook::Shell {
            cmd: format!("pwd > {}", out_file.display()),
            cwd: None,
        };
        let resolved = resolve_hook(&hook, &recipe_dir, &env(&[])).unwrap();
        match &resolved {
            ResolvedHook::Shell { cwd, .. } => assert_eq!(cwd, &recipe_dir),
            _ => panic!("expected shell hook"),
        }
        run_hook(&resolved).unwrap();

        let pwd = fs::read_to_string(&out_file).unwrap();
        assert_eq!(pwd.trim(), recipe_dir.to_string_lossy());
    }

    #[test]
    fn hok_05_shell_custom_cwd_with_env() {
        let tmp = tempfile::tempdir().unwrap();
        let xdg = tmp.path().join("cfg");
        fs::create_dir_all(&xdg).unwrap();
        let out_file = tmp.path().join("pwd.txt");

        let hook = Hook::Shell {
            cmd: format!("pwd > {}", out_file.display()),
            cwd: Some("$XDG_CONFIG_HOME".to_string()),
        };
        let e = env(&[
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ]);
        let resolved = resolve_hook(&hook, tmp.path(), &e).unwrap();
        match &resolved {
            ResolvedHook::Shell { cwd, .. } => assert_eq!(cwd, &xdg),
            _ => panic!("expected shell hook"),
        }
        run_hook(&resolved).unwrap();

        let pwd = fs::read_to_string(&out_file).unwrap();
        assert_eq!(pwd.trim(), xdg.to_string_lossy());
    }

    #[test]
    fn hok_06_recipe_reversible() {
        let reversible = Recipe {
            prehook: vec![Hook::EnsureDir {
                path: "/tmp/x".to_string(),
            }],
            posthook: vec![Hook::Chmod {
                path: "/tmp/x".to_string(),
                mode: "755".to_string(),
            }],
            ..Recipe::default()
        };
        let not_reversible = Recipe {
            posthook: vec![Hook::Shell {
                cmd: "echo hi".to_string(),
                cwd: None,
            }],
            requires: Requires::default(),
            ..Recipe::default()
        };

        assert!(is_recipe_reversible(&reversible));
        assert!(!is_recipe_reversible(&not_reversible));
    }
}
