use crate::model::LinkMode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct State {
    pub installed: HashMap<String, InstalledRecipe>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledRecipe {
    pub reversible: bool,
    pub entries: Vec<InstalledEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledEntry {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub mode: LinkMode,
    pub backup: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryStatus {
    Ok,
    Missing,
    ModifiedTarget,
    BrokenSymlink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    pub recipe: String,
    pub dst: PathBuf,
    pub status: EntryStatus,
}

pub fn check_status(state: &State) -> Vec<StatusEntry> {
    let mut out = Vec::new();
    let mut recipes: Vec<_> = state.installed.keys().cloned().collect();
    recipes.sort();

    for recipe in recipes {
        let Some(installed) = state.installed.get(&recipe) else {
            continue;
        };
        for entry in &installed.entries {
            let status = classify_entry_status(entry);
            out.push(StatusEntry {
                recipe: recipe.clone(),
                dst: entry.dst.clone(),
                status,
            });
        }
    }
    out
}

fn classify_entry_status(entry: &InstalledEntry) -> EntryStatus {
    let meta = match std::fs::symlink_metadata(&entry.dst) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return EntryStatus::Missing,
        Err(_) => return EntryStatus::Missing,
    };

    let ft = meta.file_type();
    match entry.mode {
        LinkMode::Symlink => {
            if !ft.is_symlink() {
                return EntryStatus::ModifiedTarget;
            }
            let target = match std::fs::read_link(&entry.dst) {
                Ok(t) => t,
                Err(_) => return EntryStatus::BrokenSymlink,
            };
            let resolved = if target.is_absolute() {
                target
            } else {
                entry
                    .dst
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(""))
                    .join(target)
            };
            if !resolved.exists() && std::fs::symlink_metadata(&resolved).is_err() {
                return EntryStatus::BrokenSymlink;
            }
            if paths_equivalent(&resolved, &entry.src) {
                EntryStatus::Ok
            } else {
                EntryStatus::ModifiedTarget
            }
        }
        LinkMode::Copy => {
            // Conservative: copied content may drift; we can only reliably detect presence/type.
            if ft.is_symlink() {
                // Replaced by symlink => modified.
                return EntryStatus::ModifiedTarget;
            }
            if ft.is_file() || ft.is_dir() {
                EntryStatus::Ok
            } else {
                EntryStatus::ModifiedTarget
            }
        }
    }
}

fn paths_equivalent(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => normalize_lexical(a) == normalize_lexical(b),
    }
}

fn normalize_lexical(path: &std::path::Path) -> PathBuf {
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

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("Failed to read state file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Failed to parse state file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("Failed to serialize state: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("Failed to create state directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Failed to write temp state file {path}: {source}")]
    WriteTemp {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("Failed to persist state file {path}: {source}")]
    Persist {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub fn load_state(path: &Path) -> Result<State, StateError> {
    if !path.exists() {
        return Ok(State::default());
    }
    let content = fs::read_to_string(path).map_err(|source| StateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let state = toml::from_str(&content).map_err(|source| StateError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(state)
}

pub fn save_state_atomic(path: &Path, state: &State) -> Result<(), StateError> {
    let parent = path.parent().ok_or_else(|| StateError::Persist {
        path: path.to_path_buf(),
        source: io::Error::other("state path has no parent directory"),
    })?;
    fs::create_dir_all(parent).map_err(|source| StateError::CreateDir {
        path: parent.to_path_buf(),
        source,
    })?;

    let tmp_path = temp_path_for(path);
    let body = toml::to_string_pretty(state)?;
    fs::write(&tmp_path, body).map_err(|source| StateError::WriteTemp {
        path: tmp_path.clone(),
        source,
    })?;

    fs::rename(&tmp_path, path).map_err(|source| {
        // Best-effort cleanup of temp file.
        let _ = fs::remove_file(&tmp_path);
        StateError::Persist {
            path: path.to_path_buf(),
            source,
        }
    })?;

    Ok(())
}

fn temp_path_for(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.toml");
    let pid = std::process::id();
    path.with_file_name(format!(".{file_name}.tmp-{pid}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs as unix_fs;

    #[test]
    fn sta_01_atomic_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state/state.toml");

        let mut state = State::default();
        state.installed.insert(
            "niri".to_string(),
            InstalledRecipe {
                reversible: true,
                entries: vec![InstalledEntry {
                    src: PathBuf::from("/src/niri"),
                    dst: PathBuf::from("/home/u/.config/niri"),
                    mode: LinkMode::Symlink,
                    backup: Some(PathBuf::from("/backup/niri")),
                }],
            },
        );

        save_state_atomic(&path, &state).unwrap();
        let loaded = load_state(&path).unwrap();
        assert_eq!(loaded, state);

        // Temp file must not remain.
        let parent = path.parent().unwrap();
        let leftovers: Vec<_> = fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(leftovers, vec!["state.toml".to_string()]);
    }

    #[test]
    fn sts_01_status_detects_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        let ok_dst = home.join("ok");
        let missing_dst = home.join("missing");
        let broken_dst = home.join("broken");
        let modified_dst = home.join("modified");

        let ok_src = home.join("src-ok");
        let missing_src = home.join("src-missing");
        let modified_src_expected = home.join("src-modified-expected");
        let modified_src_actual = home.join("src-modified-actual");
        std::fs::create_dir_all(&ok_src).unwrap();
        std::fs::create_dir_all(&missing_src).unwrap();
        std::fs::create_dir_all(&modified_src_expected).unwrap();
        std::fs::create_dir_all(&modified_src_actual).unwrap();

        unix_fs::symlink(&ok_src, &ok_dst).unwrap();
        // missing_dst intentionally absent
        unix_fs::symlink(home.join("nope"), &broken_dst).unwrap();
        unix_fs::symlink(&modified_src_actual, &modified_dst).unwrap();

        let mut state = State::default();
        state.installed.insert(
            "r".to_string(),
            InstalledRecipe {
                reversible: true,
                entries: vec![
                    InstalledEntry {
                        src: ok_src,
                        dst: ok_dst.clone(),
                        mode: LinkMode::Symlink,
                        backup: None,
                    },
                    InstalledEntry {
                        src: missing_src,
                        dst: missing_dst.clone(),
                        mode: LinkMode::Symlink,
                        backup: None,
                    },
                    InstalledEntry {
                        src: home.join("src-broken"),
                        dst: broken_dst.clone(),
                        mode: LinkMode::Symlink,
                        backup: None,
                    },
                    InstalledEntry {
                        src: modified_src_expected,
                        dst: modified_dst.clone(),
                        mode: LinkMode::Symlink,
                        backup: None,
                    },
                ],
            },
        );

        let report = check_status(&state);
        let find = |p: &Path| report.iter().find(|e| e.dst == p).unwrap().status.clone();

        assert_eq!(find(&ok_dst), EntryStatus::Ok);
        assert_eq!(find(&missing_dst), EntryStatus::Missing);
        assert_eq!(find(&broken_dst), EntryStatus::BrokenSymlink);
        assert_eq!(find(&modified_dst), EntryStatus::ModifiedTarget);
    }
}
