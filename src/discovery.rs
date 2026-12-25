use crate::model::{Profile, Recipe};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
#[allow(dead_code)] // fields are used by planner/executor in later sprints
pub struct RecipeEntry {
    pub name: String,
    pub source_dir: PathBuf,
    pub recipe: Recipe,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("Failed to read directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to read recipe file {path}: {source}")]
    ReadRecipe {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to parse recipe file {path}: {source}")]
    ParseRecipe {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("Failed to read profile file {path}: {source}")]
    ReadProfile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to parse profile file {path}: {source}")]
    ParseProfile {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// Scans `root` (depth 1). Ignores directories without `.recipe.toml`.
pub fn discover_recipes(root: &Path) -> Result<HashMap<String, RecipeEntry>, DiscoveryError> {
    let mut out = HashMap::new();
    let entries = fs::read_dir(root).map_err(|source| DiscoveryError::ReadDir {
        path: root.to_path_buf(),
        source,
    })?;

    for entry in entries {
        let entry = entry.map_err(|source| DiscoveryError::ReadDir {
            path: root.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|source| DiscoveryError::ReadDir {
                path: path.clone(),
                source,
            })?;
        if !file_type.is_dir() {
            continue;
        }

        let recipe_path = path.join(".recipe.toml");
        if !recipe_path.is_file() {
            continue;
        }

        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };

        let content =
            fs::read_to_string(&recipe_path).map_err(|source| DiscoveryError::ReadRecipe {
                path: recipe_path.clone(),
                source,
            })?;
        let recipe: Recipe =
            toml::from_str(&content).map_err(|source| DiscoveryError::ParseRecipe {
                path: recipe_path.clone(),
                source,
            })?;

        out.insert(
            name.clone(),
            RecipeEntry {
                name: name.clone(),
                source_dir: path,
                recipe,
            },
        );
    }

    Ok(out)
}

/// Loads `profiles/<name>.toml` from `root/profiles/`.
/// A missing `profiles/` directory yields an empty map.
pub fn load_profiles(root: &Path) -> Result<HashMap<String, Profile>, DiscoveryError> {
    let dir = root.join("profiles");
    if !dir.exists() {
        return Ok(HashMap::new());
    }
    let mut out = HashMap::new();
    for entry in fs::read_dir(&dir).map_err(|source| DiscoveryError::ReadDir {
        path: dir.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| DiscoveryError::ReadDir {
            path: dir.clone(),
            source,
        })?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let content = fs::read_to_string(&path).map_err(|source| DiscoveryError::ReadProfile {
            path: path.clone(),
            source,
        })?;
        let profile: Profile =
            toml::from_str(&content).map_err(|source| DiscoveryError::ParseProfile {
                path: path.clone(),
                source,
            })?;
        if let Some(name) = path.file_stem().and_then(|n| n.to_str()) {
            out.insert(name.to_string(), profile);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dsc_01_ignores_dirs_without_recipe() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/.recipe.toml"), "").unwrap();
        fs::create_dir(root.join("b")).unwrap();
        fs::write(root.join("b/file.txt"), "x").unwrap();

        let found = discover_recipes(root).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("a"));
    }

    #[test]
    fn dsc_02_ignores_files_in_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("niri")).unwrap();
        fs::write(root.join("niri/.recipe.toml"), "").unwrap();
        fs::write(root.join("cfgr.toml"), "[profiles]\n").unwrap();
        fs::write(root.join("README.md"), "hi").unwrap();

        let found = discover_recipes(root).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("niri"));
    }

    #[test]
    fn dsc_03_depth_one_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/.recipe.toml"), "").unwrap();
        fs::create_dir_all(root.join("a/sub")).unwrap();
        fs::write(root.join("a/sub/.recipe.toml"), "").unwrap();

        let found = discover_recipes(root).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found.contains_key("a"));
        assert!(!found.contains_key("sub"));
    }

    #[test]
    fn t49_profile_files_merge_recipes_and_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::create_dir(root.join("fish")).unwrap();
        fs::write(root.join("fish/.recipe.toml"), "").unwrap();
        fs::create_dir(root.join("niri")).unwrap();
        fs::write(root.join("niri/.recipe.toml"), "").unwrap();
        fs::write(
            root.join("profiles/base.toml"),
            "recipes = [\"fish\"]\npackages = [\"fish\", \"neovim\"]\n",
        )
        .unwrap();
        fs::write(
            root.join("profiles/desktop.toml"),
            "extends = [\"base\"]\nrecipes = [\"niri\", \"fish\"]\npackages = [\"neovim\", \"niri\"]\n",
        )
        .unwrap();

        let all = discover_recipes(root).unwrap();
        let profiles = load_profiles(root).unwrap();
        let expanded = crate::planner::expand_profile_full("desktop", &profiles, &all).unwrap();
        assert_eq!(expanded.recipes, vec!["fish", "niri"]);
        assert_eq!(
            expanded.packages,
            vec![
                crate::model::PackageSpec::System("fish".to_string()),
                crate::model::PackageSpec::System("neovim".to_string()),
                crate::model::PackageSpec::System("niri".to_string()),
            ]
        );
    }

    #[test]
    fn t50_profile_extends_cycle_fails_on_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::write(root.join("profiles/a.toml"), "extends = [\"b\"]\n").unwrap();
        fs::write(root.join("profiles/b.toml"), "extends = [\"a\"]\n").unwrap();

        let profiles = load_profiles(root).unwrap();
        let all = discover_recipes(root).unwrap();
        let err = crate::planner::expand_profile_full("a", &profiles, &all).unwrap_err();
        match err {
            crate::planner::PlanError::CyclicProfile(chain) => {
                assert!(chain.contains("a"));
                assert!(chain.contains("b"));
            }
            other => panic!("expected CyclicProfile, got {other:?}"),
        }
    }

    #[test]
    fn t51_missing_profile_fails_on_plan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("profiles")).unwrap();
        fs::write(root.join("profiles/a.toml"), "extends = [\"ghost\"]\n").unwrap();

        let profiles = load_profiles(root).unwrap();
        let all = discover_recipes(root).unwrap();
        assert_eq!(
            crate::planner::expand_profile_full("a", &profiles, &all).unwrap_err(),
            crate::planner::PlanError::MissingProfile("ghost".to_string())
        );
        assert_eq!(
            crate::planner::expand_profile_full("unknown", &profiles, &all).unwrap_err(),
            crate::planner::PlanError::MissingProfile("unknown".to_string())
        );
    }
}
