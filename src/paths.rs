use eyre::{Context, Result, eyre};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Paths {
    pub config: PathBuf,
    pub state_dir: PathBuf,
    pub socket: PathBuf,
    pub database: PathBuf,
    pub runs_dir: PathBuf,
}

impl Paths {
    pub fn new(config: Option<PathBuf>, state_dir: Option<PathBuf>) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| eyre!("HOME is not set"))?;
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"));
        let config = absolute(&config.unwrap_or_else(|| config_root.join("reveil/config.toml")))?;
        let state_dir = absolute(&state_dir.unwrap_or_else(|| state_root.join("reveil")))?;
        Ok(Self {
            socket: state_dir.join("daemon.sock"),
            database: state_dir.join("state.sqlite3"),
            runs_dir: state_dir.join("runs"),
            config,
            state_dir,
        })
    }

    pub fn ensure_state(&self) -> Result<()> {
        private_dir(&self.state_dir)?;
        private_dir(&self.runs_dir)
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.runs_dir.join(run_id)
    }
}

pub fn absolute(path: &Path) -> Result<PathBuf> {
    let expanded = if path == Path::new("~") {
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| eyre!("HOME is not set"))?)
    } else if let Ok(rest) = path.strip_prefix("~/") {
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| eyre!("HOME is not set"))?).join(rest)
    } else {
        path.to_path_buf()
    };
    Ok(if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()?.join(expanded)
    })
}

pub fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path).wrap_err_with(|| format!("create {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
