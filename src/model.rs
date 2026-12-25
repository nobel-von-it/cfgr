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

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Hash)]
#[serde(untagged)]
pub enum PackageSpec {
    /// Rust crate/binary installed via `cargo install --git <url>`.
    Cargo {
        name: String,
        cargo: String,
        #[serde(default)]
        bin: Option<String>,
    },
    /// Arbitrary git repo cloned into cache and built via shell command.
    Git {
        name: String,
        git: String,
        build: String,
        bin: String,
    },
    /// System package with optional post-install setup commands.
    SystemDetailed {
        name: String,
        #[serde(default)]
        setup: Vec<String>,
    },
    /// System package installed via paru/yay/pacman.
    System(String),
}

impl PackageSpec {
    pub fn name(&self) -> &str {
        match self {
            PackageSpec::System(name) => name,
            PackageSpec::Cargo { name, .. }
            | PackageSpec::Git { name, .. }
            | PackageSpec::SystemDetailed { name, .. } => name,
        }
    }

    /// Binary name to probe for idempotency checks.
    pub fn bin_name(&self) -> &str {
        match self {
            PackageSpec::System(name) => name,
            PackageSpec::Cargo { name, bin, .. } => bin.as_deref().unwrap_or(name),
            PackageSpec::Git { bin, .. } => bin,
            PackageSpec::SystemDetailed { name, .. } => name,
        }
    }

    pub fn provider_label(&self) -> Option<&'static str> {
        match self {
            PackageSpec::Cargo { .. } => Some("cargo"),
            PackageSpec::Git { .. } => Some("git"),
            PackageSpec::System(_) | PackageSpec::SystemDetailed { .. } => None,
        }
    }

    pub fn setup_commands(&self) -> &[String] {
        match self {
            PackageSpec::SystemDetailed { setup, .. } => setup,
            _ => &[],
        }
    }

    pub fn has_setup(&self) -> bool {
        !self.setup_commands().is_empty()
    }

    pub fn is_system(&self) -> bool {
        matches!(
            self,
            PackageSpec::System(_) | PackageSpec::SystemDetailed { .. }
        )
    }

    pub fn source(&self) -> PackageSource {
        match self {
            PackageSpec::System(_) | PackageSpec::SystemDetailed { .. } => PackageSource::System,
            PackageSpec::Cargo { .. } => PackageSource::Cargo,
            PackageSpec::Git { .. } => PackageSource::Git,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, Hash)]
#[serde(rename_all = "lowercase")]
pub enum PackageSource {
    #[default]
    System,
    Cargo,
    Git,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Deps {
    pub packages: Vec<PackageSpec>,
    pub recipes: Vec<String>,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Profile {
    pub extends: Vec<String>,
    pub recipes: Vec<String>,
    pub packages: Vec<PackageSpec>,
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
        assert_eq!(
            recipe.deps.packages,
            vec![
                PackageSpec::System("neovim".to_string()),
                PackageSpec::System("ripgrep".to_string())
            ]
        );
        assert_eq!(recipe.deps.recipes, vec!["fish"]);
        assert_eq!(recipe.deps.files, vec!["$XDG_CONFIG_HOME/fish/yy.fish"]);

        let empty: Recipe = toml::from_str("").unwrap();
        assert!(empty.deps.packages.is_empty());
    }

    #[test]
    fn t82_mixed_package_specs_parse() {
        let recipe: Recipe = toml::from_str(
            r#"
[deps]
packages = [
  "ripgrep",
  { name = "herdr", cargo = "https://github.com/example/herdr" },
  { name = "mytool", git = "https://github.com/example/mytool", build = "make", bin = "mytool" },
]
"#,
        )
        .unwrap();
        assert_eq!(
            recipe.deps.packages,
            vec![
                PackageSpec::System("ripgrep".to_string()),
                PackageSpec::Cargo {
                    name: "herdr".to_string(),
                    cargo: "https://github.com/example/herdr".to_string(),
                    bin: None,
                },
                PackageSpec::Git {
                    name: "mytool".to_string(),
                    git: "https://github.com/example/mytool".to_string(),
                    build: "make".to_string(),
                    bin: "mytool".to_string(),
                },
            ]
        );
        assert_eq!(recipe.deps.packages[1].name(), "herdr");
        assert_eq!(recipe.deps.packages[1].bin_name(), "herdr");
        let with_bin = PackageSpec::Cargo {
            name: "herdr".to_string(),
            cargo: "https://github.com/example/herdr".to_string(),
            bin: Some("herdr-bin".to_string()),
        };
        assert_eq!(with_bin.bin_name(), "herdr-bin");
    }

    #[test]
    fn t90_all_four_package_spec_forms_parse() {
        let recipe: Recipe = toml::from_str(
            r#"
[deps]
packages = [
  "ripgrep",
  { name = "rustup", setup = ["rustup default stable"] },
  { name = "herdr", cargo = "https://github.com/example/herdr", bin = "herdr-bin" },
  { name = "mytool", git = "https://github.com/example/mytool", build = "make", bin = "mytool" },
]
"#,
        )
        .unwrap();
        assert_eq!(recipe.deps.packages.len(), 4);
        assert_eq!(
            recipe.deps.packages[0],
            PackageSpec::System("ripgrep".to_string())
        );
        assert_eq!(
            recipe.deps.packages[1],
            PackageSpec::SystemDetailed {
                name: "rustup".to_string(),
                setup: vec!["rustup default stable".to_string()],
            }
        );
        assert_eq!(recipe.deps.packages[1].name(), "rustup");
        assert!(recipe.deps.packages[1].is_system());
        assert!(recipe.deps.packages[1].has_setup());
        assert!(!recipe.deps.packages[0].has_setup());
        assert!(matches!(recipe.deps.packages[2], PackageSpec::Cargo { .. }));
        assert!(matches!(recipe.deps.packages[3], PackageSpec::Git { .. }));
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
