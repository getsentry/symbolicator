use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use symbolicator_service::config::{CacheConfigs, Config};
use symbolicator_sources::{
    DirectoryLayoutType, SentryCookies, SentryCredentials, SentryToken, SourceConfig,
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};
use reqwest::Url;
use serde::Deserialize;
use tracing::level_filters::LevelFilter;

/// The default API URL
pub const DEFAULT_URL: &str = "https://sentry.io/";

/// The name of the configuration file.
pub const CONFIG_RC_FILE_NAME: &str = ".symboliclirc";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Outputs the entire symbolication result as JSON.
    Json,
    /// Outputs the crashed thread as a detailed list of frames.
    ///
    /// For a JavaScript event, this will also print a list of errors
    /// that occurred during symbolication.
    Pretty,
    /// Outputs the crashed thread as a table.
    Compact,
}

/// A Symbolicator tool that can be invoked through a Sentry endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Tool {
    /// Retrieves the metadata (system info) of an event's minidump.
    GetMetadata,
}

/// Controls whether `symbolicli` will attempt to access a Sentry server.
#[derive(Clone, Debug)]
pub enum Mode {
    Offline,
    Online {
        org: String,
        project: String,
        auth: SentryCredentials,
        base_url: reqwest::Url,
    },
}

/// A utility that provides local symbolication of Sentry events.
///
/// Provide either a valid auth token or an existing Sentry session via
/// `--auth-token`, `--auth-cookies`, `SENTRY_AUTH_TOKEN`,
/// `SENTRY_AUTH_COOKIES`, or `~/.symboliclirc`.
///
/// The output format can be controlled with the `--format` option.
#[derive(Clone, Parser, Debug)]
#[command(author, version, about, long_about)]
struct Cli {
    /// The event to symbolicate.
    ///
    /// This can either be the name of a local file (minidump or event JSON)
    /// or an event ID.
    pub event: String,

    /// The organization slug.
    #[arg(long, short)]
    pub org: Option<String>,

    /// The project slug.
    #[arg(long, short)]
    pub project: Option<String>,

    /// The URL of the sentry instance to connect to.
    ///
    /// Defaults to `https://sentry.io/`.
    #[arg(long)]
    pub url: Option<String>,

    /// The Sentry auth token to use to access the event and DIFs.
    ///
    /// This can alternatively be passed via the `SENTRY_AUTH_TOKEN` environment variable
    /// or `~/.symboliclirc`.
    #[arg(long = "auth-token")]
    pub auth_token: Option<String>,

    /// A raw Cookie header value from an existing Sentry session.
    ///
    /// This can alternatively be passed via the `SENTRY_AUTH_COOKIES` environment variable
    /// or `~/.symboliclirc`.
    #[arg(long = "auth-cookies", conflicts_with = "auth_token")]
    pub auth_cookies: Option<String>,

    /// The output format.
    #[arg(long, value_enum, default_value = "json")]
    format: OutputFormat,

    /// Run in offline mode, i.e., don't access the Sentry server.
    ///
    /// In offline mode symbolicli will still access manually configured symbol sources.
    /// JavaScript symbolication is currently not supported in offline mode.
    #[arg(long)]
    offline: bool,

    /// The severity level of logging output.
    ///
    /// Possible values:
    /// off, error, warn, info, debug, trace
    #[arg(long, value_enum, default_value = "info")]
    log_level: LevelFilter,

    /// Disallow scraping of JavaScript source and sourcemap files
    /// from the internet.
    ///
    /// This flag has no effect on native symbolication.
    #[arg(long)]
    no_scrape: bool,

    /// An additional directory containing native symbols.
    ///
    /// Format: `[<layout>:]<path>`
    ///
    /// The symbol path is optionally prefixed with the symbol layout. The layout defaults to `unified`.
    ///
    /// Supported layouts: native, symstore, symstore_index2, ssqp,
    /// debuginfod, unified, slashsymbols, nnsymstore.
    #[arg(long)]
    symbols: Option<SymbolsPath>,

    /// Whether to extract variables from the minidump.
    #[arg(long)]
    extract_variables: bool,

    /// Whether to apply source server information embedded in debug files.
    #[arg(long)]
    use_srcsrv: bool,

    /// Invoke a Symbolicator tool on the event through Sentry instead of
    /// symbolicating it locally.
    ///
    /// The event must be given as an event ID. Tool calls are not supported
    /// in offline mode.
    #[arg(long, value_enum, conflicts_with = "offline")]
    tool: Option<Tool>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
struct ConfigFile {
    pub org: Option<String>,
    pub project: Option<String>,
    pub url: Option<String>,
    pub auth: Option<SentryCredentials>,
    pub cache_dir: Option<PathBuf>,
    pub sources: Vec<SourceConfig>,
}

impl ConfigFile {
    pub fn parse(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(buf) => toml::from_str(&buf).context("Could not parse configuration file"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), "Configuration file not found");
                Ok(Self::default())
            }
            Err(e) => Err(e).context(format!(
                "Could not read configuration file at {}",
                path.display()
            )),
        }
    }
}

/// A local symbols path with an associated directory layout type.
#[derive(Clone, Debug)]
pub struct SymbolsPath {
    pub path: PathBuf,
    pub layout_type: DirectoryLayoutType,
}

impl FromStr for SymbolsPath {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let path = s
            .split_once(':')
            // Be lenient on the conversion, the path may contain a `:`.
            .and_then(|(layout, path)| Some((parse_layout_type(layout)?, path.into())))
            .map(|(layout_type, path)| Self { path, layout_type })
            .unwrap_or_else(|| Self {
                path: s.into(),
                layout_type: DirectoryLayoutType::Unified,
            });

        Ok(path)
    }
}

fn parse_layout_type(s: &str) -> Option<DirectoryLayoutType> {
    Some(match s {
        "native" => DirectoryLayoutType::Native,
        "symstore" => DirectoryLayoutType::Symstore,
        "symstore_index2" => DirectoryLayoutType::SymstoreIndex2,
        "ssqp" => DirectoryLayoutType::Ssqp,
        "debuginfod" => DirectoryLayoutType::Debuginfod,
        "unified" => DirectoryLayoutType::Unified,
        "slashsymbols" => DirectoryLayoutType::SlashSymbols,
        "nnsymstore" => DirectoryLayoutType::NnSymStore,
        _ => return None,
    })
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub event_id: String,
    pub symbolicator_config: Config,
    pub output_format: OutputFormat,
    pub log_level: LevelFilter,
    pub mode: Mode,
    pub symbols: Option<SymbolsPath>,
    pub scraping_enabled: bool,
    pub extract_variables: bool,
    pub apply_source_server_info: bool,
    pub tool: Option<Tool>,
}

impl Settings {
    pub fn get() -> Result<Self> {
        let Cli {
            event,
            org,
            project,
            url,
            auth_token,
            auth_cookies,
            format,
            offline,
            log_level,
            no_scrape,
            symbols,
            extract_variables,
            use_srcsrv,
            tool,
        } = Cli::parse();

        let global_config_path = find_global_config_file()?;
        let mut global_config_file = ConfigFile::parse(&global_config_path)?;
        let mut project_config_file = match find_project_config_file() {
            Some(path) if path != global_config_path => ConfigFile::parse(&path)?,
            _ => ConfigFile::default(),
        };

        let mode = if offline {
            Mode::Offline
        } else {
            let Some(auth) = get_sentry_auth(
                auth_token,
                auth_cookies,
                &project_config_file,
                &global_config_file,
            ) else {
                bail!(
                    "No auth token or cookies provided. Pass `--auth-token`, `--auth-cookies`, `SENTRY_AUTH_TOKEN`, or `SENTRY_AUTH_COOKIES`."
                );
            };

            let sentry_url = url
                .as_deref()
                .or(project_config_file.url.as_deref())
                .or(global_config_file.url.as_deref())
                .unwrap_or(DEFAULT_URL);

            let sentry_url = Url::parse(sentry_url).context("Invalid sentry URL")?;
            let url = sentry_url.join("/api/0/").unwrap();

            let Some(org) = org
                .or_else(|| project_config_file.org.take())
                .or_else(|| global_config_file.org.take())
            else {
                bail!(
                    "No organization provided. Pass it either via the `--org` option or put it in .symboliclirc."
                );
            };

            let Some(project) = project
                .or_else(|| project_config_file.project.take())
                .or_else(|| global_config_file.project.take())
            else {
                bail!(
                    "No project provided. Pass it either via the `--project` option or put it in .symboliclirc."
                );
            };

            Mode::Online {
                base_url: url,
                org,
                project,
                auth,
            }
        };

        let symbolicator_config = {
            let mut sources = project_config_file.sources;
            sources.append(&mut global_config_file.sources);

            let cache_dir = project_config_file
                .cache_dir
                .or(global_config_file.cache_dir);

            if let Some(path) = cache_dir.as_ref() {
                std::fs::create_dir_all(path)?;
            }

            let mut caches = CacheConfigs::default();
            caches.downloaded.retry_misses_after = Some(Duration::ZERO);
            caches.derived.retry_misses_after = Some(Duration::ZERO);

            Config {
                sources: Arc::from(sources),
                cache_dir,
                connect_to_reserved_ips: true,
                caches,
                ..Default::default()
            }
        };

        let args = Settings {
            event_id: event,
            symbolicator_config,
            output_format: format,
            log_level,
            mode,
            symbols,
            scraping_enabled: !no_scrape,
            extract_variables,
            apply_source_server_info: use_srcsrv,
            tool,
        };

        Ok(args)
    }
}

fn get_sentry_auth(
    auth_token: Option<String>,
    auth_cookies: Option<String>,
    project_config_file: &ConfigFile,
    global_config_file: &ConfigFile,
) -> Option<SentryCredentials> {
    {
        let token = auth_token
            .clone()
            .map(SentryToken)
            .map(SentryCredentials::Token);
        let cookies = auth_cookies
            .clone()
            .map(SentryCookies)
            .map(SentryCredentials::Cookies);

        token.or(cookies)
    }
    .or_else(|| {
        let token = std::env::var("SENTRY_AUTH_TOKEN")
            .ok()
            .map(SentryToken)
            .map(SentryCredentials::Token);
        let cookies = std::env::var("SENTRY_AUTH_COOKIES")
            .ok()
            .map(SentryCookies)
            .map(SentryCredentials::Cookies);

        token.or(cookies)
    })
    .or_else(|| project_config_file.auth.clone())
    .or_else(|| global_config_file.auth.clone())
}

fn find_global_config_file() -> Result<PathBuf> {
    dirs::home_dir()
        .ok_or_else(|| anyhow!("Could not find home dir"))
        .map(|mut path| {
            path.push(CONFIG_RC_FILE_NAME);
            path
        })
}

fn find_project_config_file() -> Option<PathBuf> {
    std::env::current_dir().ok().and_then(|mut path| {
        loop {
            path.push(CONFIG_RC_FILE_NAME);
            if path.exists() {
                return Some(path);
            }
            path.set_file_name("symbolicli.toml");
            if path.exists() {
                return Some(path);
            }
            path.pop();
            if !path.pop() {
                return None;
            }
        }
    })
}
