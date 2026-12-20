//! `scrapr config ...`

use crate::cli::ConfigAction;
use crate::{CliError, Context};
use scrapr_core::config::{CONFIG_TEMPLATE, find_chrome, find_yt_dlp};
use std::path::Path;

fn found(path: Option<&Path>) -> String {
    match path {
        Some(p) => p.display().to_string(),
        None => "not found".to_string(),
    }
}

/// The `mcp_servers` entry for Hermes (`~/.hermes/config.yaml`) that starts
/// the executable at `exe` as an MCP server.
///
/// `timeout` is Hermes' limit for one tool call. It stays above scrapr's
/// own (`mcp.call_timeout_secs`, 240 by default), so that a slow call ends
/// with scrapr's answer rather than with Hermes giving up.
pub(crate) fn hermes_snippet(exe: &Path) -> String {
    // A single-quoted YAML string takes backslashes as they are; only a
    // quote has to be doubled.
    let command = exe.display().to_string().replace('\'', "''");
    format!(
        "mcp_servers:\n  scrapr:\n    command: '{command}'\n    args: ['mcp']\n    \
         timeout: 300\n    connect_timeout: 60\n"
    )
}

pub fn run(ctx: &Context, action: &ConfigAction) -> Result<u8, CliError> {
    match action {
        ConfigAction::Path => {
            let config_file = ctx.paths.config_file();
            let source = match &ctx.source {
                Some(p) => format!("{} (loaded)", p.display()),
                None => format!("{} (not present, using defaults)", config_file.display()),
            };
            println!("home:     {}", ctx.paths.home.display());
            println!("config:   {source}");
            println!(
                "cache:    {}",
                ctx.config
                    .cache
                    .path
                    .clone()
                    .unwrap_or_else(|| ctx.paths.cache_db())
                    .display()
            );
            println!("profiles: {}", ctx.paths.profiles_dir().display());
            Ok(0)
        }
        ConfigAction::Show => {
            let source = match &ctx.source {
                Some(p) => p.display().to_string(),
                None => "built-in defaults".to_string(),
            };
            let toml = ctx
                .config
                .redacted()
                .to_toml_string()
                .map_err(|e| CliError::Setup(e.to_string()))?;
            println!("# source: {source}");
            print!("{toml}");
            Ok(0)
        }
        ConfigAction::Init { force } => {
            let path = ctx.paths.config_file();
            if path.exists() && !force {
                return Err(CliError::Setup(format!(
                    "{} already exists (use --force to overwrite)",
                    path.display()
                )));
            }
            std::fs::create_dir_all(&ctx.paths.home).map_err(|e| {
                CliError::Setup(format!("cannot create {}: {e}", ctx.paths.home.display()))
            })?;
            std::fs::write(&path, CONFIG_TEMPLATE)
                .map_err(|e| CliError::Setup(format!("cannot write {}: {e}", path.display())))?;
            println!("wrote {}", path.display());
            Ok(0)
        }
        ConfigAction::Check => {
            let chrome = find_chrome(&ctx.config.browser);
            let yt_dlp = find_yt_dlp(&ctx.config.youtube);
            println!("chrome:   {}", found(chrome.as_deref()));
            println!("yt-dlp:   {}", found(yt_dlp.as_deref()));
            // Only whether the file exists is reported, never what is in it.
            match &ctx.config.cookie_file {
                Some(p) if p.is_file() => println!("cookies:  {} (present)", p.display()),
                Some(p) => println!("cookies:  {} (missing)", p.display()),
                None => println!("cookies:  none configured"),
            }
            let profile = ctx
                .paths
                .profile_dir(&ctx.config.browser.profile)
                .map_err(|e| CliError::Setup(e.to_string()))?;
            println!(
                "profile:  {} ({})",
                profile.display(),
                if profile.is_dir() {
                    "exists"
                } else {
                    "not created yet"
                }
            );
            Ok(if chrome.is_some() && yt_dlp.is_some() {
                0
            } else {
                1
            })
        }
        ConfigAction::Hermes => {
            let exe = std::env::current_exe()
                .map_err(|e| CliError::Setup(format!("cannot tell where scrapr is: {e}")))?;
            println!("# Add this to ~/.hermes/config.yaml (merge with an existing mcp_servers:),");
            println!("# then reload Hermes' MCP servers. See docs/HERMES.md.");
            print!("{}", hermes_snippet(&exe));
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hermes_entry_names_the_executable_and_the_mcp_command() {
        let snippet = hermes_snippet(Path::new(r"C:\Program Files\scrapr\scrapr.exe"));
        assert_eq!(
            snippet,
            "mcp_servers:\n  scrapr:\n    command: 'C:\\Program Files\\scrapr\\scrapr.exe'\n    \
             args: ['mcp']\n    timeout: 300\n    connect_timeout: 60\n"
        );
        // A quote in the path cannot end the YAML string early.
        let odd = hermes_snippet(Path::new("/home/o'neil/bin/scrapr"));
        assert!(
            odd.contains("command: '/home/o''neil/bin/scrapr'\n"),
            "{odd}"
        );
    }
}
