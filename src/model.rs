use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Recipe {
    pub target: Option<String>,
    pub links: HashMap<String, LinkSpec>,
    pub deps: Deps,
    pub prehook: Vec<Hook>,
    pub posthook: Vec<Hook>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum LinkSpec {
    Simple(String),
    Detailed {
        dst: String,
        #[serde(default)]
        mode: LinkMode,
    },
}

impl LinkSpec {
    pub fn dst(&self) -> &str {
        match self {
            LinkSpec::Simple(dst) => dst,
            LinkSpec::Detailed { dst, .. } => dst,
        }
    }

    pub fn mode(&self) -> LinkMode {
        match self {
            LinkSpec::Simple(_) => LinkMode::Symlink,
            LinkSpec::Detailed { mode, .. } => *mode,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LinkMode {
    #[default]
    Symlink,
    Copy,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Deps {
    pub packages: Vec<String>,
    pub recipes: Vec<String>,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    pub extends: Vec<String>,
    pub recipes: Vec<String>,
    pub packages: Vec<String>,
    pub exclude_recipes: Vec<String>,
    pub exclude_packages: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Hook {
    GitClone {
        repo: String,
        dst: String,
        #[serde(default)]
        update: bool,
    },
    EnsureDir {
        path: String,
    },
    Chmod {
        path: String,
        mode: String,
    },
    SystemdEnable {
        unit: String,
        #[serde(default = "default_true")]
        user: bool,
    },
    Shell {
        cmd: String,
        cwd: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mod_01_empty_recipe() {
        let recipe: Recipe = toml::from_str("").unwrap();
        assert_eq!(recipe.target, None);
        assert!(recipe.links.is_empty());
        assert!(recipe.deps.packages.is_empty());
        assert!(recipe.deps.recipes.is_empty());
        assert!(recipe.deps.files.is_empty());
        assert!(recipe.prehook.is_empty());
        assert!(recipe.posthook.is_empty());
    }

    #[test]
    fn t74_deps_section_parses() {
        let recipe: Recipe = toml::from_str(
            r#"
[deps]
packages = ["neovim", "ripgrep"]
recipes = ["fish"]
files = ["$XDG_CONFIG_HOME/fish/yy.fish"]
"#,
        )
        .unwrap();
        assert_eq!(recipe.deps.packages, vec!["neovim", "ripgrep"]);
        assert_eq!(recipe.deps.recipes, vec!["fish"]);
        assert_eq!(recipe.deps.files, vec!["$XDG_CONFIG_HOME/fish/yy.fish"]);

        let empty: Recipe = toml::from_str("").unwrap();
        assert!(empty.deps.packages.is_empty());
    }

    #[test]
    fn mod_02_target_override() {
        let recipe: Recipe = toml::from_str(r#"target = "$XDG_CONFIG_HOME/nvim""#).unwrap();
        assert_eq!(recipe.target.as_deref(), Some("$XDG_CONFIG_HOME/nvim"));
    }

    #[test]
    fn mod_03_linkspec_simple() {
        let recipe: Recipe = toml::from_str(
            r#"
[links]
"config.toml" = "$CARGO_HOME/config.toml"
"#,
        )
        .unwrap();
        let link = recipe.links.get("config.toml").unwrap();
        assert_eq!(
            link,
            &LinkSpec::Simple("$CARGO_HOME/config.toml".to_string())
        );
        assert_eq!(link.mode(), LinkMode::Symlink);
    }

    #[test]
    fn mod_04_linkspec_detailed_copy() {
        let recipe: Recipe = toml::from_str(
            r#"
[links]
"a" = { dst = "/b", mode = "copy" }
"#,
        )
        .unwrap();
        let link = recipe.links.get("a").unwrap();
        assert_eq!(
            link,
            &LinkSpec::Detailed {
                dst: "/b".to_string(),
                mode: LinkMode::Copy
            }
        );
    }

    #[test]
    fn mod_05_linkspec_detailed_default_mode() {
        let recipe: Recipe = toml::from_str(
            r#"
[links]
"a" = { dst = "/b" }
"#,
        )
        .unwrap();
        let link = recipe.links.get("a").unwrap();
        assert_eq!(
            link,
            &LinkSpec::Detailed {
                dst: "/b".to_string(),
                mode: LinkMode::Symlink
            }
        );
    }

    #[test]
    fn mod_06_mixed_linkspecs() {
        let recipe: Recipe = toml::from_str(
            r#"
[links]
"config.toml" = "$CARGO_HOME/config.toml"
"theme" = { dst = "/tmp/theme", mode = "copy" }
"#,
        )
        .unwrap();
        assert!(matches!(
            recipe.links.get("config.toml").unwrap(),
            LinkSpec::Simple(_)
        ));
        assert!(matches!(
            recipe.links.get("theme").unwrap(),
            LinkSpec::Detailed {
                mode: LinkMode::Copy,
                ..
            }
        ));
    }

    #[test]
    fn mod_07_broken_toml() {
        let err = toml::from_str::<Recipe>("target = [unclosed").unwrap_err();
        let _ = err.to_string();
    }
}
