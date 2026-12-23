use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub trait EnvProvider {
    fn get(&self, key: &str) -> Option<String>;
}

#[derive(Debug, Default)]
pub struct SystemEnv;

impl EnvProvider for SystemEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

impl EnvProvider for HashMap<String, String> {
    fn get(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl<T: EnvProvider + ?Sized> EnvProvider for &T {
    fn get(&self, key: &str) -> Option<String> {
        (**self).get(key)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EnvError {
    #[error("Undefined environment variable: {0}")]
    UndefinedVar(String),
    #[error("Cannot resolve home directory (~)")]
    MissingHome,
}

/// Expands `~`, `$VAR`, and `${VAR}` with XDG fallbacks.
pub fn expand_path(input: &str, env: &dyn EnvProvider) -> Result<PathBuf, EnvError> {
    let expanded = expand_tilde(input, env)?;
    let expanded = expand_vars(&expanded, env)?;
    Ok(PathBuf::from(expanded))
}

fn expand_tilde(input: &str, env: &dyn EnvProvider) -> Result<String, EnvError> {
    if input == "~" {
        return home_dir(env).map(|p| p.to_string_lossy().into_owned());
    }
    if let Some(rest) = input.strip_prefix("~/") {
        let home = home_dir(env)?;
        return Ok(home.join(rest).to_string_lossy().into_owned());
    }
    Ok(input.to_string())
}

fn home_dir(env: &dyn EnvProvider) -> Result<PathBuf, EnvError> {
    env.get("HOME")
        .map(PathBuf::from)
        .ok_or(EnvError::MissingHome)
}

fn xdg_fallback(key: &str, env: &dyn EnvProvider) -> Result<Option<String>, EnvError> {
    let home = || home_dir(env).map(|p| p.to_string_lossy().into_owned());
    let value = match key {
        "XDG_CONFIG_HOME" => Some(format!("{}/.config", home()?)),
        "XDG_DATA_HOME" => Some(format!("{}/.local/share", home()?)),
        "XDG_CACHE_HOME" => Some(format!("{}/.cache", home()?)),
        "XDG_STATE_HOME" => Some(format!("{}/.local/state", home()?)),
        _ => None,
    };
    Ok(value)
}

fn expand_vars(input: &str, env: &dyn EnvProvider) -> Result<String, EnvError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch != '$' {
            out.push(ch);
            continue;
        }

        match chars.peek().copied() {
            Some('{') => {
                chars.next(); // consume '{'
                let mut name = String::new();
                let mut closed = false;
                while let Some(&c) = chars.peek() {
                    chars.next();
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    name.push(c);
                }
                if !closed || name.is_empty() {
                    return Err(EnvError::UndefinedVar(name));
                }
                out.push_str(&lookup_var(&name, env)?);
            }
            Some(c) if is_var_start(c) => {
                let mut name = String::new();
                name.push(c);
                chars.next();
                while let Some(&c) = chars.peek() {
                    if is_var_continue(c) {
                        name.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push_str(&lookup_var(&name, env)?);
            }
            // Lone '$' or unsupported syntax: keep literally.
            Some(other) => {
                out.push('$');
                out.push(other);
                chars.next();
            }
            None => out.push('$'),
        }
    }

    Ok(out)
}

fn lookup_var(name: &str, env: &dyn EnvProvider) -> Result<String, EnvError> {
    if let Some(value) = env.get(name) {
        return Ok(value);
    }
    if let Some(fallback) = xdg_fallback(name, env)? {
        return Ok(fallback);
    }
    Err(EnvError::UndefinedVar(name.to_string()))
}

fn is_var_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_var_continue(c: char) -> bool {
    c == '_' || c.is_ascii_alphanumeric()
}

/// Returns the default target dir ($XDG_CONFIG_HOME) for recipes without explicit target.
pub fn default_target_dir(env: &dyn EnvProvider) -> Result<PathBuf, EnvError> {
    let base = lookup_var("XDG_CONFIG_HOME", env)?;
    Ok(Path::new(&base).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn env_01_basic_tilde() {
        let e = env(&[("HOME", "/home/u")]);
        assert_eq!(
            expand_path("~/foo", &e).unwrap(),
            PathBuf::from("/home/u/foo")
        );
    }

    #[test]
    fn env_02_single_tilde() {
        let e = env(&[("HOME", "/home/u")]);
        assert_eq!(expand_path("~", &e).unwrap(), PathBuf::from("/home/u"));
    }

    #[test]
    fn env_03_tilde_in_middle_not_expanded() {
        let e = env(&[("HOME", "/home/u")]);
        assert_eq!(
            expand_path("/tmp/~backup", &e).unwrap(),
            PathBuf::from("/tmp/~backup")
        );
    }

    #[test]
    fn env_04_missing_home() {
        let e = HashMap::new();
        assert_eq!(expand_path("~/foo", &e).unwrap_err(), EnvError::MissingHome);
    }

    #[test]
    fn env_05_simple_var() {
        let e = env(&[("CARGO_HOME", "/opt/cargo")]);
        assert_eq!(
            expand_path("$CARGO_HOME/config.toml", &e).unwrap(),
            PathBuf::from("/opt/cargo/config.toml")
        );
    }

    #[test]
    fn env_06_braced_var_adjacent_text() {
        let e = env(&[("BASE", "/tmp/app")]);
        assert_eq!(
            expand_path("${BASE}_dir/file", &e).unwrap(),
            PathBuf::from("/tmp/app_dir/file")
        );
    }

    #[test]
    fn env_07_multiple_vars() {
        let e = env(&[("A", "/a"), ("B", "b"), ("C", "c")]);
        assert_eq!(
            expand_path("$A/$B/${C}", &e).unwrap(),
            PathBuf::from("/a/b/c")
        );
    }

    #[test]
    fn env_08_unknown_var_errors() {
        let e = HashMap::new();
        assert_eq!(
            expand_path("$UNKNOWN/file", &e).unwrap_err(),
            EnvError::UndefinedVar("UNKNOWN".to_string())
        );
    }

    #[test]
    fn env_09_xdg_fallback() {
        let e = env(&[("HOME", "/home/u")]);
        assert_eq!(
            expand_path("$XDG_CONFIG_HOME/niri", &e).unwrap(),
            PathBuf::from("/home/u/.config/niri")
        );
    }

    #[test]
    fn env_10_xdg_override() {
        let e = env(&[("HOME", "/home/u"), ("XDG_CONFIG_HOME", "/custom")]);
        assert_eq!(
            expand_path("$XDG_CONFIG_HOME/niri", &e).unwrap(),
            PathBuf::from("/custom/niri")
        );
    }

    #[test]
    fn env_11_all_xdg_fallbacks() {
        let e = env(&[("HOME", "/h")]);
        assert_eq!(
            expand_path("$XDG_CONFIG_HOME", &e).unwrap(),
            PathBuf::from("/h/.config")
        );
        assert_eq!(
            expand_path("$XDG_DATA_HOME", &e).unwrap(),
            PathBuf::from("/h/.local/share")
        );
        assert_eq!(
            expand_path("$XDG_CACHE_HOME", &e).unwrap(),
            PathBuf::from("/h/.cache")
        );
        assert_eq!(
            expand_path("$XDG_STATE_HOME", &e).unwrap(),
            PathBuf::from("/h/.local/state")
        );
    }

    #[test]
    fn env_12_xdg_fallback_missing_home() {
        let e = HashMap::new();
        assert_eq!(
            expand_path("$XDG_CONFIG_HOME/a", &e).unwrap_err(),
            EnvError::MissingHome
        );
    }
}
