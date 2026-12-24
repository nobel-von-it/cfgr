use crate::env::EnvProvider;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BinCheck {
    Provided,
    NotProvided,
    #[default]
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum PkgError {
    #[error("Package manager binary not found in PATH: {0}")]
    ManagerNotFound(String),
    #[error("Unsupported package manager: {0}")]
    UnsupportedManager(String),
    #[error("No supported package manager found (tried paru, yay, pacman)")]
    NoManagerDetected,
    #[error("Command '{program}' failed to start: {source}")]
    CommandStart {
        program: String,
        #[source]
        source: io::Error,
    },
    #[error("Command '{program}' exited with {status}: {stderr}")]
    CommandStatus {
        program: String,
        status: String,
        stderr: String,
    },
    #[error("Command '{program}' produced non-utf8 output")]
    CommandOutputUtf8 { program: String },
}

pub trait PackageManager {
    fn name(&self) -> &'static str;
    fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>, PkgError>;
    fn install(&self, pkgs: &[String]) -> Result<(), PkgError>;
    fn remove(&self, pkgs: &[String]) -> Result<(), PkgError>;
    fn list_explicit(&self) -> Result<HashSet<String>, PkgError>;
    fn check_provides(&self, pkgs: &[String], bin: &str) -> BinCheck;
}

pub fn detect_package_manager(
    env: &dyn EnvProvider,
) -> Result<Box<dyn PackageManager>, PkgError> {
    if let Some(forced) = env.get("CFGR_PKG_MANAGER") {
        let forced = forced.trim().to_string();
        if forced.is_empty() {
            return Err(PkgError::ManagerNotFound(forced));
        }
        if !binary_in_path(&forced, env) {
            return Err(PkgError::ManagerNotFound(forced));
        }
        return manager_from_name(&forced);
    }

    for name in ["paru", "yay", "pacman"] {
        if binary_in_path(name, env) {
            return manager_from_name(name);
        }
    }
    Err(PkgError::NoManagerDetected)
}

fn manager_from_name(name: &str) -> Result<Box<dyn PackageManager>, PkgError> {
    match name {
        "paru" => Ok(Box::new(Paru)),
        "yay" => Ok(Box::new(Yay)),
        "pacman" => Ok(Box::new(Pacman)),
        other => Err(PkgError::UnsupportedManager(other.to_string())),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Pacman;
#[derive(Debug, Clone, Copy)]
pub struct Paru;
#[derive(Debug, Clone, Copy)]
pub struct Yay;

impl PackageManager for Pacman {
    fn name(&self) -> &'static str {
        "pacman"
    }
    fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>, PkgError> {
        filter_installed_with_pacman(pkgs)
    }
    fn install(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_install("sudo", &["pacman", "-S", "--needed", "--"], pkgs)
    }
    fn remove(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_remove("sudo", &["pacman", "-R", "-n", "--"], pkgs)
    }
    fn list_explicit(&self) -> Result<HashSet<String>, PkgError> {
        list_explicit_pacman()
    }
    fn check_provides(&self, pkgs: &[String], bin: &str) -> BinCheck {
        check_provides_pacman_file_db(pkgs, bin)
    }
}

impl PackageManager for Paru {
    fn name(&self) -> &'static str {
        "paru"
    }
    fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>, PkgError> {
        filter_installed_with_pacman(pkgs)
    }
    fn install(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_install("paru", &["-S", "--needed", "--"], pkgs)
    }
    fn remove(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_remove("paru", &["-R", "-n", "--"], pkgs)
    }
    fn list_explicit(&self) -> Result<HashSet<String>, PkgError> {
        list_explicit_pacman()
    }
    fn check_provides(&self, pkgs: &[String], bin: &str) -> BinCheck {
        // Conservative: AUR helpers may install packages not in pacman -Fl; avoid false negative.
        let _ = (pkgs, bin);
        BinCheck::Unknown
    }
}

impl PackageManager for Yay {
    fn name(&self) -> &'static str {
        "yay"
    }
    fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>, PkgError> {
        filter_installed_with_pacman(pkgs)
    }
    fn install(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_install("yay", &["-S", "--needed", "--"], pkgs)
    }
    fn remove(&self, pkgs: &[String]) -> Result<(), PkgError> {
        run_remove("yay", &["-R", "-n", "--"], pkgs)
    }
    fn list_explicit(&self) -> Result<HashSet<String>, PkgError> {
        list_explicit_pacman()
    }
    fn check_provides(&self, pkgs: &[String], bin: &str) -> BinCheck {
        let _ = (pkgs, bin);
        BinCheck::Unknown
    }
}

fn filter_installed_with_pacman(pkgs: &[String]) -> Result<HashSet<String>, PkgError> {
    let mut installed = HashSet::new();
    if pkgs.is_empty() {
        return Ok(installed);
    }
    // Query in one call. pacman -Q returns exit code 1 if some packages are missing,
    // so parse stdout regardless and ignore "was not found" errors.
    let mut cmd = Command::new("pacman");
    cmd.arg("-Qq").arg("--");
    for p in pkgs {
        cmd.arg(p);
    }
    let out = cmd.output().map_err(|source| PkgError::CommandStart {
        program: "pacman".to_string(),
        source,
    })?;
    let stdout = String::from_utf8(out.stdout).map_err(|_| PkgError::CommandOutputUtf8 {
        program: "pacman".to_string(),
    })?;
    for line in stdout.lines() {
        let name = line.trim();
        if !name.is_empty() {
            installed.insert(name.to_string());
        }
    }
    // stderr may include "package 'x' was not found" which is expected.
    if out.status.success() || out.status.code() == Some(1) {
        return Ok(installed);
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(PkgError::CommandStatus {
        program: "pacman -Qq".to_string(),
        status: out.status.to_string(),
        stderr,
    })
}

fn list_explicit_pacman() -> Result<HashSet<String>, PkgError> {
    let out = Command::new("pacman")
        .args(["-Qqe"])
        .output()
        .map_err(|source| PkgError::CommandStart {
            program: "pacman".to_string(),
            source,
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(PkgError::CommandStatus {
            program: "pacman -Qqe".to_string(),
            status: out.status.to_string(),
            stderr,
        });
    }
    let stdout = String::from_utf8(out.stdout).map_err(|_| PkgError::CommandOutputUtf8 {
        program: "pacman".to_string(),
    })?;
    Ok(stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn run_install(program: &str, base_args: &[&str], pkgs: &[String]) -> Result<(), PkgError> {
    if pkgs.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new(program);
    cmd.args(base_args);
    for p in pkgs {
        cmd.arg(p);
    }
    // Inherit stdio so package manager can prompt for sudo/password.
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = cmd.status().map_err(|source| PkgError::CommandStart {
        program: program.to_string(),
        source,
    })?;
    if !status.success() {
        return Err(PkgError::CommandStatus {
            program: program.to_string(),
            status: status.to_string(),
            stderr: String::new(),
        });
    }
    Ok(())
}

fn run_remove(program: &str, base_args: &[&str], pkgs: &[String]) -> Result<(), PkgError> {
    if pkgs.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new(program);
    cmd.args(base_args);
    for p in pkgs {
        cmd.arg(p);
    }
    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let status = cmd.status().map_err(|source| PkgError::CommandStart {
        program: program.to_string(),
        source,
    })?;
    if !status.success() {
        return Err(PkgError::CommandStatus {
            program: program.to_string(),
            status: status.to_string(),
            stderr: String::new(),
        });
    }
    Ok(())
}

/// Detects a package manager when needed. `CFGR_PKG_MANAGER` is always honored and
/// validated (so a bad explicit value fails on `Plan`); auto-detection is skipped
/// only when no packages are declared and no explicit override was given.
pub fn detect_for_plan(
    env: &dyn EnvProvider,
    declared_packages: &[String],
) -> Result<Option<Box<dyn PackageManager>>, PkgError> {
    if env.get("CFGR_PKG_MANAGER").is_some() || !declared_packages.is_empty() {
        return detect_package_manager(env).map(Some);
    }
    Ok(None)
}

fn check_provides_pacman_file_db(pkgs: &[String], bin: &str) -> BinCheck {
    if pkgs.is_empty() {
        return BinCheck::NotProvided;
    }
    // Use pacman -Fl for listed packages and look for common bin paths.
    // If file DB is unavailable, return Unknown (DoD requires no failure on fresh system).
    let mut cmd = Command::new("pacman");
    cmd.arg("-Fl").arg("--");
    for p in pkgs {
        cmd.arg(p);
    }
    let out = match cmd.output() {
        Ok(o) => o,
        Err(_) => return BinCheck::Unknown,
    };
    if !out.status.success() {
        // Fresh system without -Fy / missing file DB / package not in sync db.
        return BinCheck::Unknown;
    }
    let stdout = match String::from_utf8(out.stdout) {
        Ok(s) => s,
        Err(_) => return BinCheck::Unknown,
    };
    let suffixes = [
        format!("/usr/bin/{bin}"),
        format!("/bin/{bin}"),
        format!("/usr/local/bin/{bin}"),
    ];
    for line in stdout.lines() {
        // format: "<pkg> <path>"
        let Some((_pkg, path)) = line.split_once(' ') else {
            continue;
        };
        let path = path.trim();
        if suffixes.iter().any(|s| path == s) {
            return BinCheck::Provided;
        }
    }
    BinCheck::NotProvided
}

/// Returns sorted explicit packages that are not declared by any active profile/recipe.
pub fn unaccounted_explicit(
    explicit: &HashSet<String>,
    declared: &HashSet<String>,
) -> Vec<String> {
    let mut out: Vec<String> = explicit.difference(declared).cloned().collect();
    out.sort();
    out
}

pub fn binary_in_path(bin: &str, env: &dyn EnvProvider) -> bool {
    if bin.contains('/') {
        return Path::new(bin).is_file();
    }
    let Some(path_var) = env.get("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if is_executable_file(&candidate) {
            return true;
        }
    }
    false
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Debug, Default)]
    pub(crate) struct MockPackageManager {
        pub installed: HashSet<String>,
        pub explicit: HashSet<String>,
        pub provides: BinCheck,
        pub filter_calls: RefCell<Vec<Vec<String>>>,
        pub install_calls: RefCell<Vec<Vec<String>>>,
        pub remove_calls: RefCell<Vec<Vec<String>>>,
    }

    impl PackageManager for MockPackageManager {
        fn name(&self) -> &'static str {
            "mock"
        }
        fn filter_installed(&self, pkgs: &[String]) -> Result<HashSet<String>, PkgError> {
            self.filter_calls.borrow_mut().push(pkgs.to_vec());
            Ok(pkgs
                .iter()
                .filter(|p| self.installed.contains(*p))
                .cloned()
                .collect())
        }
        fn install(&self, pkgs: &[String]) -> Result<(), PkgError> {
            self.install_calls.borrow_mut().push(pkgs.to_vec());
            Ok(())
        }
        fn remove(&self, pkgs: &[String]) -> Result<(), PkgError> {
            self.remove_calls.borrow_mut().push(pkgs.to_vec());
            Ok(())
        }
        fn list_explicit(&self) -> Result<HashSet<String>, PkgError> {
            Ok(self.explicit.clone())
        }
        fn check_provides(&self, _pkgs: &[String], _bin: &str) -> BinCheck {
            self.provides
        }
    }

    pub(crate) fn make_fake_executable(dir: &Path, name: &str) {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).unwrap();
        }
    }

    pub(crate) fn path_env(dir: &Path) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert("PATH".to_string(), dir.to_string_lossy().to_string());
        env
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn t52_cfgr_pkg_manager_priority_and_missing_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        testing::make_fake_executable(&bin_dir, "paru");
        testing::make_fake_executable(&bin_dir, "yay");
        testing::make_fake_executable(&bin_dir, "pacman");

        let mut env = HashMap::new();
        env.insert("PATH".to_string(), bin_dir.to_string_lossy().to_string());

        let pm = detect_package_manager(&env).unwrap();
        assert_eq!(pm.name(), "paru");

        env.insert("CFGR_PKG_MANAGER".to_string(), "pacman".to_string());
        let pm = detect_package_manager(&env).unwrap();
        assert_eq!(pm.name(), "pacman");

        env.insert("CFGR_PKG_MANAGER".to_string(), "ghost-pkg-manager".to_string());
        assert!(matches!(
            detect_package_manager(&env),
            Err(PkgError::ManagerNotFound(name)) if name == "ghost-pkg-manager"
        ));

        // Even with no declared packages, an explicit invalid override fails on Plan.
        assert!(matches!(
            detect_for_plan(&env, &[]),
            Err(PkgError::ManagerNotFound(_))
        ));

        testing::make_fake_executable(&bin_dir, "unknown-pkg-manager");
        env.insert("CFGR_PKG_MANAGER".to_string(), "unknown-pkg-manager".to_string());
        assert!(matches!(
            detect_package_manager(&env),
            Err(PkgError::UnsupportedManager(_))
        ));
    }

    #[test]
    fn t62_unaccounted_explicit_is_exact_difference() {
        let explicit: HashSet<String> = ["a", "b", "dep", "c"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let declared: HashSet<String> = ["a", "c"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(unaccounted_explicit(&explicit, &declared), vec!["b", "dep"]);
    }
}
