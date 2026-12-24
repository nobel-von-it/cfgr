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
