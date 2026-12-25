use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(name = "cfgr", about = "Declarative dotfiles manager")]
pub struct Cli {
    /// Root directory containing recipe folders (defaults to current directory)
    #[arg(long, global = true)]
    pub root: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Generate a self-documenting .recipe.toml or profiles/<name>.toml template
    Init {
        /// Generate a profile template instead of a recipe template
        #[arg(long)]
        profile: Option<String>,

        /// Overwrite an existing template file
        #[arg(long)]
        force: bool,
    },
    /// List discovered recipes
    List,
    /// Apply recipes (build plan, optionally dry-run)
    Apply {
        /// Recipe names to apply
        #[arg(value_name = "RECIPE")]
        recipes: Vec<String>,

        /// Profile name from profiles/<name>.toml
        #[arg(long)]
        profile: Option<String>,

        /// Print planned actions without changing the filesystem
        #[arg(long)]
        dry_run: bool,

        /// Exclude a recipe or package by name (repeatable)
        #[arg(short = 'x', long = "exclude", value_name = "NAME")]
        exclude: Vec<String>,

        /// Skip interactive tree confirmation before applying
        #[arg(long)]
        yes: bool,
    },
    /// Print the extends -> recipes -> packages tree of a profile
    Tree {
        /// Profile name from profiles/<name>.toml
        #[arg(value_name = "PROFILE")]
        profile: String,

        /// Exclude a recipe or package by name (repeatable)
        #[arg(short = 'x', long = "exclude", value_name = "NAME")]
        exclude: Vec<String>,
    },
    /// Show installation status from state
    Status,
    /// Remove installed recipes
    Remove {
        /// Recipe names to remove
        #[arg(value_name = "RECIPE", required = true)]
        recipes: Vec<String>,

        /// Force removal of non-reversible recipes (shell hooks were used)
        #[arg(long)]
        force: bool,

        /// Also remove cfgr-owned packages no longer referenced by any recipe/profile
        #[arg(long)]
        purge_packages: bool,
    },
    /// Report explicitly installed system packages not declared in profiles/recipes
    Doctor,
}
