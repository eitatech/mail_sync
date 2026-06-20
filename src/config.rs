use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize, Debug, Clone)]
pub struct ConfigData {
    pub host: String,
    pub user: String,
    pub password: String,
    pub user_env: Option<String>,
    pub password_env: Option<String>,
    pub include: Option<String>,
    pub exclude: Option<String>,
    pub insecure: Option<bool>,
}

#[derive(Debug)]
pub struct AccountConfig {
    pub src: ConfigData,
    pub dst: ConfigData,
}

#[derive(Debug)]
pub struct Config {
    pub accounts: Vec<AccountConfig>,
    pub folder_map: HashMap<String, String>,
    pub threads: usize,
}

// --- Raw TOML structures ---

#[derive(Deserialize, Debug)]
struct RawConfig {
    src: Option<RawServerData>,
    dst: Option<RawServerData>,
    accounts_file: Option<String>,
    settings: Option<Settings>,
    accounts: Option<Vec<RawAccount>>,
    #[serde(default)]
    folder_map: HashMap<String, String>,
    #[serde(default)]
    threads: Option<usize>,
}

#[derive(Deserialize, Debug)]
struct Settings {
    accounts_file: Option<String>,
    threads: Option<usize>,
}

#[derive(Deserialize, Debug, Clone)]
struct RawServerData {
    host: String,
    user: Option<String>,
    password: Option<String>,
    user_env: Option<String>,
    password_env: Option<String>,
    include: Option<String>,
    exclude: Option<String>,
    insecure: Option<bool>,
}

#[derive(Deserialize, Debug)]
struct RawAccount {
    src: RawServerData,
    dst: RawServerData,
}

impl Config {
    pub fn new(config: PathBuf) -> anyhow::Result<Self> {
        let toml_str = std::fs::read_to_string(&config)?;
        let raw: RawConfig = toml::from_str(&toml_str)?;

        let mut accounts = Vec::new();

        let settings = raw.settings;
        let accounts_file = raw.accounts_file.or_else(|| settings.as_ref().and_then(|s| s.accounts_file.clone()));

        // 1. If accounts_file is present, load from CSV
        if let Some(accounts_file) = accounts_file {
            let src = raw.src.as_ref().ok_or_else(|| anyhow::anyhow!("[src] section is required when using accounts_file"))?;
            let dst = raw.dst.as_ref().ok_or_else(|| anyhow::anyhow!("[dst] section is required when using accounts_file"))?;
            let csv_path = resolve_path(&config, &accounts_file);
            let csv_accounts = load_csv_accounts(&csv_path, src, dst)?;
            accounts.extend(csv_accounts);
        }

        // 2. If inline accounts are present, load them
        if let Some(inline_accounts) = raw.accounts {
            for acc in inline_accounts {
                accounts.push(AccountConfig {
                    src: raw_to_config_data(acc.src),
                    dst: raw_to_config_data(acc.dst),
                });
            }
        }

        // 3. If neither CSV nor inline accounts, treat as legacy single account
        if accounts.is_empty() {
            let src = raw.src.ok_or_else(|| anyhow::anyhow!("[src] section is required"))?;
            let dst = raw.dst.ok_or_else(|| anyhow::anyhow!("[dst] section is required"))?;
            accounts.push(AccountConfig {
                src: raw_to_config_data(src),
                dst: raw_to_config_data(dst),
            });
        }

        // Resolve environment variable overrides for credentials
        for account in &mut accounts {
            account.src.resolve_env()?;
            account.dst.resolve_env()?;
        }

        let threads = raw.threads
            .or_else(|| settings.as_ref().and_then(|s| s.threads))
            .unwrap_or(5);

        Ok(Config { accounts, folder_map: raw.folder_map, threads })
    }
}

fn resolve_path(toml_path: &Path, file_path: &str) -> PathBuf {
    let path = Path::new(file_path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        toml_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(path)
    }
}

fn raw_to_config_data(raw: RawServerData) -> ConfigData {
    ConfigData {
        host: raw.host,
        user: raw.user.unwrap_or_default(),
        password: raw.password.unwrap_or_default(),
        user_env: raw.user_env,
        password_env: raw.password_env,
        include: raw.include,
        exclude: raw.exclude,
        insecure: raw.insecure,
    }
}

fn merge_server_with_credentials(server: &RawServerData, user: String, password: String) -> ConfigData {
    ConfigData {
        host: server.host.clone(),
        user,
        password,
        user_env: server.user_env.clone(),
        password_env: server.password_env.clone(),
        include: server.include.clone(),
        exclude: server.exclude.clone(),
        insecure: server.insecure,
    }
}

// --- CSV Loading ---

fn load_csv_accounts(
    path: &Path,
    src_server: &RawServerData,
    dst_server: &RawServerData,
) -> anyhow::Result<Vec<AccountConfig>> {
    let mut reader = csv::Reader::from_path(path)?;
    let headers = reader.headers()?.clone();

    let format = detect_csv_format(&headers)?;
    let mut accounts = Vec::new();

    match format {
        CsvFormat::TwoCols => {
            for result in reader.records() {
                let record = result?;
                let user = record.get(0).unwrap_or("").to_string();
                let password = record.get(1).unwrap_or("").to_string();
                accounts.push(AccountConfig {
                    src: merge_server_with_credentials(src_server, user.clone(), password.clone()),
                    dst: merge_server_with_credentials(dst_server, user, password),
                });
            }
        }
        CsvFormat::FourCols => {
            for result in reader.records() {
                let record = result?;
                let src_user = record.get(0).unwrap_or("").to_string();
                let src_password = record.get(1).unwrap_or("").to_string();
                let dst_user = record.get(2).unwrap_or("").to_string();
                let dst_password = record.get(3).unwrap_or("").to_string();
                accounts.push(AccountConfig {
                    src: merge_server_with_credentials(src_server, src_user, src_password),
                    dst: merge_server_with_credentials(dst_server, dst_user, dst_password),
                });
            }
        }
    }

    Ok(accounts)
}

#[derive(Debug, Clone, Copy)]
enum CsvFormat {
    TwoCols,
    FourCols,
}

fn detect_csv_format(headers: &csv::StringRecord) -> anyhow::Result<CsvFormat> {
    let cols: Vec<&str> = headers.iter().map(|s| s.trim()).collect();

    if cols.len() == 2 && cols[0].eq_ignore_ascii_case("user") && cols[1].eq_ignore_ascii_case("password") {
        return Ok(CsvFormat::TwoCols);
    }

    if cols.len() == 4
        && cols[0].eq_ignore_ascii_case("src_user")
        && cols[1].eq_ignore_ascii_case("src_password")
        && cols[2].eq_ignore_ascii_case("dst_user")
        && cols[3].eq_ignore_ascii_case("dst_password")
    {
        return Ok(CsvFormat::FourCols);
    }

    anyhow::bail!(
        "Unsupported CSV format. Expected headers: 'user,password' or 'src_user,src_password,dst_user,dst_password'. Got: {}",
        headers.iter().collect::<Vec<_>>().join(", ")
    )
}

impl ConfigData {
    fn resolve_env(&mut self) -> anyhow::Result<()> {
        if let Some(user_env) = &self.user_env {
            if let Ok(val) = std::env::var(user_env) {
                self.user = val;
            } else {
                tracing::warn!("Environment variable {} not set, falling back to config user", user_env);
            }
        }
        if let Some(password_env) = &self.password_env {
            if let Ok(val) = std::env::var(password_env) {
                self.password = val;
            } else {
                tracing::warn!("Environment variable {} not set, falling back to config password", password_env);
            }
        }
        Ok(())
    }
}

