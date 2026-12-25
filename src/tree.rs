use crate::discovery::RecipeEntry;
use crate::model::{PackageSpec, Profile};
use crate::planner::{Exclusions, PlanError, expand_profile_with_exclusions};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    Profile,
    Recipe,
    Package,
    File,
    Group,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeNode {
    pub name: String,
    pub kind: NodeKind,
    /// True when this node was already fully expanded elsewhere (diamond dependency).
    pub repeated: bool,
    /// True when filtered out by `exclude_*` or `-x`.
    pub excluded: bool,
    pub children: Vec<TreeNode>,
}

impl TreeNode {
    fn group(name: &str) -> Self {
        Self {
            name: name.to_string(),
            kind: NodeKind::Group,
            repeated: false,
            excluded: false,
            children: Vec::new(),
        }
    }

    fn label(&self) -> String {
        let mut label = match self.kind {
            NodeKind::Profile => format!("@{}", self.name),
            NodeKind::Recipe => format!("cfg:{}", self.name),
            NodeKind::Package => format!("pkg:{}", self.name),
            NodeKind::File => format!("file:{}", self.name),
            NodeKind::Group => self.name.clone(),
        };
        if self.excluded {
            label.push_str(" [excluded]");
        }
        if self.repeated {
            label.push_str(" (*)");
        }
        label
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTree {
    pub root: TreeNode,
    pub warnings: Vec<String>,
}

/// Read-only validation and rendering of a profile's `extends` -> recipes -> packages graph.
pub fn build_profile_tree(
    profile_name: &str,
    profiles: &HashMap<String, Profile>,
    all_recipes: &HashMap<String, RecipeEntry>,
    cli_exclusions: &Exclusions,
) -> Result<ProfileTree, PlanError> {
    let expanded =
        expand_profile_with_exclusions(profile_name, profiles, all_recipes, cli_exclusions)?;

    let excluded_recipes: HashSet<String> = expanded
        .excluded_recipes
        .iter()
        .cloned()
        .chain(cli_exclusions.recipes.iter().cloned())
        .collect();
    let excluded_packages: HashSet<String> = expanded
        .excluded_packages
        .iter()
        .cloned()
        .chain(cli_exclusions.packages.iter().cloned())
        .collect();

    let mut ctx = TreeContext {
        profiles,
        all_recipes,
        excluded_recipes,
        excluded_packages,
        seen: HashSet::new(),
        stack: HashSet::new(),
    };

    let root = ctx.profile_node(profile_name);
    Ok(ProfileTree {
        root,
        warnings: expanded.warnings,
    })
}

/// Builds a compact tree for `apply` when recipes were selected directly.
pub fn build_selection_tree(
    selected: &[String],
    all_recipes: &HashMap<String, RecipeEntry>,
    cli_exclusions: &Exclusions,
) -> TreeNode {
    let mut root = TreeNode {
        name: "plan".to_string(),
        kind: NodeKind::Group,
        repeated: false,
        excluded: false,
        children: Vec::new(),
    };
    let mut recipes = TreeNode::group("recipes");
    let mut packages = TreeNode::group("packages");
    let mut seen_recipes = HashSet::new();
    let mut seen_packages = HashSet::new();

    for name in selected {
        if seen_recipes.insert(name.clone()) {
            recipes.children.push(TreeNode {
                name: name.clone(),
                kind: NodeKind::Recipe,
                repeated: false,
                excluded: cli_exclusions.recipes.contains(name),
                children: Vec::new(),
            });
        }
        if let Some(entry) = all_recipes.get(name) {
            for pkg in &entry.recipe.deps.packages {
                let pkg_name = pkg.name().to_string();
                if seen_packages.insert(pkg_name.clone()) {
                    packages.children.push(TreeNode {
                        name: pkg_label(pkg),
                        kind: NodeKind::Package,
                        repeated: false,
                        excluded: cli_exclusions.packages.contains(&pkg_name),
                        children: Vec::new(),
                    });
                }
            }
        }
    }

    if !recipes.children.is_empty() {
        root.children.push(recipes);
    }
    if !packages.children.is_empty() {
        root.children.push(packages);
    }
    root
}

struct TreeContext<'a> {
    profiles: &'a HashMap<String, Profile>,
    all_recipes: &'a HashMap<String, RecipeEntry>,
    excluded_recipes: HashSet<String>,
    excluded_packages: HashSet<String>,
    seen: HashSet<(NodeKind, String)>,
    stack: HashSet<(NodeKind, String)>,
}

impl TreeContext<'_> {
    fn profile_node(&mut self, name: &str) -> TreeNode {
        let key = (NodeKind::Profile, name.to_string());
        if self.stack.contains(&key) || self.seen.contains(&key) {
            return TreeNode {
                name: name.to_string(),
                kind: NodeKind::Profile,
                repeated: true,
                excluded: false,
                children: Vec::new(),
            };
        }

        self.stack.insert(key.clone());
        self.seen.insert(key.clone());

        let mut node = TreeNode {
            name: name.to_string(),
            kind: NodeKind::Profile,
            repeated: false,
            excluded: false,
            children: Vec::new(),
        };
        if let Some(profile) = self.profiles.get(name) {
            if !profile.extends.is_empty() {
                let mut group = TreeNode::group("extends");
                for parent in &profile.extends {
                    group.children.push(self.profile_node(parent));
                }
                node.children.push(group);
            }
            if !profile.recipes.is_empty() {
                let mut group = TreeNode::group("recipes");
                for recipe in &profile.recipes {
                    group.children.push(self.recipe_node(recipe));
                }
                node.children.push(group);
            }
            if !profile.packages.is_empty() {
                let mut group = TreeNode::group("packages");
                for pkg in &profile.packages {
                    group.children.push(self.package_node(
                        pkg.name(),
                        pkg.provider_label(),
                        pkg.has_setup(),
                    ));
                }
                node.children.push(group);
            }
        }
        self.stack.remove(&key);
        node
    }

    fn recipe_node(&mut self, name: &str) -> TreeNode {
        let excluded = self.excluded_recipes.contains(name);
        let key = (NodeKind::Recipe, name.to_string());
        if self.stack.contains(&key) || self.seen.contains(&key) {
            return TreeNode {
                name: name.to_string(),
                kind: NodeKind::Recipe,
                repeated: true,
                excluded,
                children: Vec::new(),
            };
        }
        if excluded {
            return TreeNode {
                name: name.to_string(),
                kind: NodeKind::Recipe,
                repeated: false,
                excluded: true,
                children: Vec::new(),
            };
        }

        self.stack.insert(key.clone());
        self.seen.insert(key.clone());

        let mut node = TreeNode {
            name: name.to_string(),
            kind: NodeKind::Recipe,
            repeated: false,
            excluded: false,
            children: Vec::new(),
        };
        if let Some(entry) = self.all_recipes.get(name) {
            if !entry.recipe.deps.recipes.is_empty() {
                let mut group = TreeNode::group("recipes");
                for dep in &entry.recipe.deps.recipes {
                    group.children.push(self.recipe_node(dep));
                }
                node.children.push(group);
            }
            if !entry.recipe.deps.packages.is_empty() {
                let mut group = TreeNode::group("packages");
                for pkg in &entry.recipe.deps.packages {
                    group.children.push(self.package_node(
                        pkg.name(),
                        pkg.provider_label(),
                        pkg.has_setup(),
                    ));
                }
                node.children.push(group);
            }
            if !entry.recipe.deps.files.is_empty() {
                let mut group = TreeNode::group("files");
                for file in &entry.recipe.deps.files {
                    group.children.push(TreeNode {
                        name: file.clone(),
                        kind: NodeKind::File,
                        repeated: false,
                        excluded: false,
                        children: Vec::new(),
                    });
                }
                node.children.push(group);
            }
        }
        self.stack.remove(&key);
        node
    }

    fn package_node(&mut self, name: &str, provider: Option<&str>, has_setup: bool) -> TreeNode {
        let excluded = self.excluded_packages.contains(name);
        let key = (NodeKind::Package, name.to_string());
        let repeated = !excluded && self.seen.contains(&key);
        if !excluded {
            self.seen.insert(key);
        }
        let mut label = match provider {
            Some(p) => format!("{name} ({p})"),
            None => name.to_string(),
        };
        if has_setup {
            label.push_str(" (+setup)");
        }
        TreeNode {
            name: label,
            kind: NodeKind::Package,
            repeated,
            excluded,
            children: Vec::new(),
        }
    }
}

fn pkg_label(spec: &PackageSpec) -> String {
    let mut label = match spec.provider_label() {
        Some(p) => format!("{} ({p})", spec.name()),
        None => spec.name().to_string(),
    };
    if spec.has_setup() {
        label.push_str(" (+setup)");
    }
    label
}

/// Renders a tree using box-drawing characters.
pub fn render_tree(root: &TreeNode) -> String {
    let mut out = format!("{}\n", root.label());
    let count = root.children.len();
    for (idx, child) in root.children.iter().enumerate() {
        render_node(child, "", idx + 1 == count, &mut out);
    }
    out
}

fn render_node(node: &TreeNode, prefix: &str, is_last: bool, out: &mut String) {
    let connector = if is_last { "└── " } else { "├── " };
    out.push_str(prefix);
    out.push_str(connector);
    out.push_str(&node.label());
    out.push('\n');

    let child_prefix = if is_last {
        format!("{prefix}    ")
    } else {
        format!("{prefix}│   ")
    };
    let count = node.children.len();
    for (idx, child) in node.children.iter().enumerate() {
        render_node(child, &child_prefix, idx + 1 == count, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Deps, Recipe};
    use std::fs;
    use std::path::Path;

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

    fn fixture() -> (
        tempfile::TempDir,
        HashMap<String, RecipeEntry>,
        HashMap<String, Profile>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut all = HashMap::new();
        all.extend([entry("fish", Recipe::default(), root)]);
        all.extend([entry("niri", Recipe::default(), root)]);
        all.extend([entry(
            "yazi",
            Recipe {
                deps: Deps {
                    recipes: vec!["fish".to_string()],
                    files: vec!["$XDG_CONFIG_HOME/yazi/yazi.toml".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            },
            root,
        )]);

        let mut profiles = HashMap::new();
        profiles.insert(
            "base".to_string(),
            Profile {
                recipes: vec!["fish".to_string()],
                packages: vec![
                    PackageSpec::System("firefox".to_string()),
                    PackageSpec::System("neovim".to_string()),
                ],
                ..Default::default()
            },
        );
        profiles.insert(
            "work".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                recipes: vec!["niri".to_string(), "yazi".to_string()],
                packages: vec![
                    PackageSpec::System("yazi".to_string()),
                    PackageSpec::System("git".to_string()),
                ],
                ..Default::default()
            },
        );
        (tmp, all, profiles)
    }

    #[test]
    fn t71_tree_renders_hierarchy_read_only() {
        let (_tmp, all, profiles) = fixture();
        let tree = build_profile_tree("work", &profiles, &all, &Exclusions::default()).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.starts_with("@work\n"));
        assert!(rendered.contains("extends"));
        assert!(rendered.contains("@base"));
        assert!(rendered.contains("recipes"));
        assert!(rendered.contains("cfg:fish"));
        assert!(rendered.contains("cfg:niri"));
        assert!(rendered.contains("packages"));
        assert!(rendered.contains("pkg:firefox"));
        assert!(rendered.contains("pkg:neovim"));
        assert!(rendered.contains("pkg:git"));
        assert!(tree.warnings.is_empty());
    }

    #[test]
    fn t80_t81_prefixed_nodes_and_typed_excludes() {
        let (_tmp, all, profiles) = fixture();
        let tree = build_profile_tree("work", &profiles, &all, &Exclusions::default()).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("@work"));
        assert!(rendered.contains("cfg:yazi"));
        assert!(rendered.contains("pkg:yazi"));
        assert!(rendered.contains("file:$XDG_CONFIG_HOME/yazi/yazi.toml"));

        let cli = Exclusions::from_cli(&["pkg:yazi".to_string()]);
        let tree = build_profile_tree("work", &profiles, &all, &cli).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("pkg:yazi [excluded]"));
        assert!(!rendered.contains("cfg:yazi [excluded]"));
    }

    #[test]
    fn t72_diamond_dependency_marked_repeated() {
        let (_tmp, all, mut profiles) = fixture();
        profiles.insert(
            "other".to_string(),
            Profile {
                recipes: vec!["fish".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "combo".to_string(),
            Profile {
                extends: vec!["base".to_string(), "other".to_string()],
                ..Default::default()
            },
        );

        let tree = build_profile_tree("combo", &profiles, &all, &Exclusions::default()).unwrap();
        let rendered = render_tree(&tree.root);
        assert_eq!(rendered.matches("cfg:fish (*)").count(), 1);
        assert!(rendered.contains("cfg:fish\n"));

        // Diamond via extends: base appears once, repeated branch marked (*).
        profiles.insert(
            "left".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "right".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                ..Default::default()
            },
        );
        profiles.insert(
            "diamond".to_string(),
            Profile {
                extends: vec!["left".to_string(), "right".to_string()],
                ..Default::default()
            },
        );
        let tree = build_profile_tree("diamond", &profiles, &all, &Exclusions::default()).unwrap();
        let rendered = render_tree(&tree.root);
        assert_eq!(rendered.matches("@base (*)").count(), 1);
        assert!(rendered.contains("pkg:firefox"));
        assert_eq!(rendered.matches("pkg:firefox").count(), 1);
    }

    #[test]
    fn t73_excluded_nodes_marked_in_tree() {
        let (_tmp, all, mut profiles) = fixture();
        profiles.insert(
            "work".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                recipes: vec!["niri".to_string()],
                exclude_packages: vec!["firefox".to_string()],
                ..Default::default()
            },
        );
        let cli = Exclusions::from_cli(&["fish".to_string()]);
        let tree = build_profile_tree("work", &profiles, &all, &cli).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("pkg:firefox [excluded]"));
        assert!(rendered.contains("cfg:fish [excluded]"));

        // Profile-level exclude_recipes also shows [excluded].
        profiles.insert(
            "work2".to_string(),
            Profile {
                extends: vec!["base".to_string()],
                exclude_recipes: vec!["fish".to_string()],
                ..Default::default()
            },
        );
        let tree = build_profile_tree("work2", &profiles, &all, &Exclusions::default()).unwrap();
        assert!(render_tree(&tree.root).contains("cfg:fish [excluded]"));
    }

    #[test]
    fn tree_validation_errors_and_warnings() {
        let (_tmp, all, profiles) = fixture();
        let cli = Exclusions::from_cli(&["unknown".to_string()]);
        let tree = build_profile_tree("work", &profiles, &all, &cli).unwrap();
        assert_eq!(tree.warnings.len(), 1);
        assert!(tree.warnings[0].starts_with("[WARN]"));

        let cli = Exclusions::from_cli(&["cfg:fish".to_string()]);
        let err = build_profile_tree("work", &profiles, &all, &cli).unwrap_err();
        assert_eq!(
            err,
            PlanError::CannotExclude {
                name: "fish".to_string(),
                required_by: "yazi".to_string()
            }
        );

        assert_eq!(
            build_profile_tree("ghost", &profiles, &all, &Exclusions::default()).unwrap_err(),
            PlanError::MissingProfile("ghost".to_string())
        );
    }

    #[test]
    fn t87_t88_t99_tree_package_providers_setup_and_exclusion() {
        let all: HashMap<String, RecipeEntry> = HashMap::new();
        let mut profiles = HashMap::new();
        profiles.insert(
            "rust".to_string(),
            Profile {
                packages: vec![
                    PackageSpec::SystemDetailed {
                        name: "rustup".to_string(),
                        setup: vec!["rustup default stable".to_string()],
                    },
                    PackageSpec::Cargo {
                        name: "herdr".to_string(),
                        cargo: "https://example/herdr".to_string(),
                        bin: None,
                    },
                    PackageSpec::Git {
                        name: "mytool".to_string(),
                        git: "https://example/mytool".to_string(),
                        build: "make".to_string(),
                        bin: "mytool".to_string(),
                    },
                ],
                ..Default::default()
            },
        );
        let tree = build_profile_tree("rust", &profiles, &all, &Exclusions::default()).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("pkg:rustup (+setup)"));
        assert!(rendered.contains("pkg:herdr (cargo)"));
        assert!(rendered.contains("pkg:mytool (git)"));

        let cli = Exclusions::from_cli(&["pkg:herdr".to_string()]);
        let tree = build_profile_tree("rust", &profiles, &all, &cli).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("pkg:herdr (cargo) [excluded]"));
        assert!(!rendered.contains("pkg:mytool (git) [excluded]"));

        // Plain -x also matches by package name.
        let cli = Exclusions::from_cli(&["mytool".to_string()]);
        let tree = build_profile_tree("rust", &profiles, &all, &cli).unwrap();
        let rendered = render_tree(&tree.root);
        assert!(rendered.contains("pkg:mytool (git) [excluded]"));
        assert!(!rendered.contains("pkg:herdr (cargo) [excluded]"));
    }

    #[test]
    fn tree_build_does_not_touch_fs() {
        let (tmp, all, profiles) = fixture();
        let before: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
        let tree = build_profile_tree("work", &profiles, &all, &Exclusions::default()).unwrap();
        let _ = render_tree(&tree.root);
        let after: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(before.len(), after.len());
    }
}
