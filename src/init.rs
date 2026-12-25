use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("Cannot determine directory name for {0}")]
    MissingDirName(PathBuf),
    #[error("Invalid profile name: {0}")]
    InvalidProfileName(String),
    #[error("Refusing to overwrite existing file {0}; use --force")]
    AlreadyExists(PathBuf),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Generates a self-documenting `.recipe.toml` template for a config directory.
pub fn recipe_template(dir_name: &str) -> String {
    format!(
        r#"# cfgr recipe template for `{dir_name}`
# An empty recipe links this whole directory to `target` below.
target = "$XDG_CONFIG_HOME/{dir_name}"

# Uncomment and adapt the sections you need:

# [links]
# "config.toml" = "$XDG_CONFIG_HOME/{dir_name}/config.toml"
# "theme.css" = {{ dst = "$XDG_CONFIG_HOME/{dir_name}/theme.css", mode = "copy" }}

# [deps]
# packages = ["{dir_name}"]
# # Alternative package specs also work in `packages = [...]`:
# #   {{ name = "herdr", cargo = "https://github.com/example/herdr" }}
# #   {{ name = "mytool", git = "https://github.com/example/mytool", build = "make", bin = "mytool" }}
# #   {{ name = "rustup", setup = ["rustup default stable"] }}
# recipes = ["fish"]
# files = ["$XDG_CONFIG_HOME/{dir_name}/config.toml"]

# [[prehook]]
# action = "ensure_dir"
# path = "$XDG_CONFIG_HOME/{dir_name}"

# [[posthook]]
# action = "shell"
# cmd = "echo '{dir_name} applied'"
"#
    )
}

/// Generates a self-documenting `profiles/<name>.toml` template.
pub fn profile_template(profile_name: &str) -> String {
    format!(
        r#"# cfgr profile template for `{profile_name}`
# Uncomment and adapt the sections you need:

# extends = ["base"]

# recipes = ["niri", "fish"]

# packages = ["firefox"]
# # Mixed package sources:
# #   "ripgrep"
# #   {{ name = "herdr", cargo = "https://github.com/example/herdr" }}
# #   {{ name = "mytool", git = "https://github.com/example/mytool", build = "make", bin = "mytool" }}
# #   {{ name = "rustup", setup = ["rustup default stable"] }}

# exclude_recipes = []
# exclude_packages = []
"#
    )
}

/// Creates `<root>/.recipe.toml` unless it already exists and `force` is false.
pub fn init_recipe(root: &Path, force: bool) -> Result<PathBuf, InitError> {
    let dir_name = root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| InitError::MissingDirName(root.to_path_buf()))?;
    let path = root.join(".recipe.toml");
    write_if_allowed(&path, &recipe_template(dir_name), force)?;
    Ok(path)
}

/// Creates `<root>/profiles/<name>.toml` unless it already exists and `force` is false.
pub fn init_profile(root: &Path, name: &str, force: bool) -> Result<PathBuf, InitError> {
    let name = name.strip_suffix(".toml").unwrap_or(name);
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(InitError::InvalidProfileName(name.to_string()));
    }
    let dir = root.join("profiles");
    fs::create_dir_all(&dir).map_err(|source| InitError::Io {
        path: dir.clone(),
        source,
    })?;
    let path = dir.join(format!("{name}.toml"));
    write_if_allowed(&path, &profile_template(name), force)?;
    Ok(path)
}

fn write_if_allowed(path: &Path, contents: &str, force: bool) -> Result<(), InitError> {
    if !force && path.exists() {
        return Err(InitError::AlreadyExists(path.to_path_buf()));
    }
    fs::write(path, contents).map_err(|source| InitError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Profile, Recipe};

    #[test]
    fn t63_init_recipe_creates_valid_template() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("niri");
        fs::create_dir_all(&dir).unwrap();

        let path = init_recipe(&dir, false).unwrap();
        assert_eq!(path, dir.join(".recipe.toml"));

        let body = fs::read_to_string(&path).unwrap();
        assert!(body.contains(r#"target = "$XDG_CONFIG_HOME/niri""#));
        let recipe: Recipe = toml::from_str(&body).unwrap();
        assert_eq!(recipe.target.as_deref(), Some("$XDG_CONFIG_HOME/niri"));
        assert!(recipe.links.is_empty());
        assert!(recipe.deps.packages.is_empty());
        assert!(recipe.deps.recipes.is_empty());
        assert!(recipe.deps.files.is_empty());
        assert!(recipe.prehook.is_empty());
        assert!(recipe.posthook.is_empty());

        // Commented examples must mention all documented sections.
        for snippet in [
            "[links]",
            "[deps]",
            "packages =",
            "recipes =",
            "files =",
            "[[prehook]]",
            "[[posthook]]",
        ] {
            assert!(body.contains(snippet));
        }
        assert!(!body.contains("depends_on"));
        assert!(!body.contains("[requires]"));
        for snippet in ["cargo =", "git =", "setup ="] {
            assert!(body.contains(snippet));
        }

        // T76: uncommenting [deps] yields a valid recipe with populated deps.
        let expanded = body
            .replace("# [deps]", "[deps]")
            .replace("# packages =", "packages =")
            .replace("# recipes =", "recipes =")
            .replace("# files =", "files =");
        let parsed: Recipe = toml::from_str(&expanded).unwrap();
        assert_eq!(
            parsed.deps.packages,
            vec![crate::model::PackageSpec::System("niri".to_string())]
        );
        assert_eq!(parsed.deps.recipes, vec!["fish"]);
        assert_eq!(parsed.deps.files, vec!["$XDG_CONFIG_HOME/niri/config.toml"]);
    }

    #[test]
    fn t64_init_overwrite_protection_and_force() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("niri");
        fs::create_dir_all(&dir).unwrap();

        let path = init_recipe(&dir, false).unwrap();
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, "custom = true\n").unwrap();

        let err = init_recipe(&dir, false).unwrap_err();
        assert!(matches!(err, InitError::AlreadyExists(_)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "custom = true\n");

        init_recipe(&dir, true).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn t65_init_profile_creates_valid_template() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let path = init_profile(root, "work", false).unwrap();
        assert_eq!(path, root.join("profiles/work.toml"));
        let body = fs::read_to_string(&path).unwrap();
        let profile: Profile = toml::from_str(&body).unwrap();
        assert_eq!(profile, Profile::default());

        for snippet in [
            "extends =",
            "recipes =",
            "packages =",
            "exclude_recipes =",
            "exclude_packages =",
            "cargo =",
            "git =",
            "setup =",
        ] {
            assert!(body.contains(snippet));
        }

        let err = init_profile(root, "work", false).unwrap_err();
        assert!(matches!(err, InitError::AlreadyExists(_)));
        init_profile(root, "work", true).unwrap();
    }

    #[test]
    fn init_rejects_invalid_profile_names() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(
            init_profile(tmp.path(), "../evil", false),
            Err(InitError::InvalidProfileName(_))
        ));
        assert!(matches!(
            init_profile(tmp.path(), "", false),
            Err(InitError::InvalidProfileName(_))
        ));
    }
}
