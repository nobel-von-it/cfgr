use crate::model::Recipe;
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
}
