//! `scrapr login ...` and `scrapr check-login ...`
//!
//! Logging in is always done by the user, by hand, in a visible browser
//! window. Nothing here asks for, reads or prints a password, a one-time
//! code or a cookie value.

use crate::cli::{CheckLoginArgs, GlobalArgs, LoginArgs};
use crate::output;
use crate::{CliError, load_context, setup};
use scrapr_core::{LoginCheck, LoginState, Scrapr, resolve_site};
use std::time::Duration;

/// The human-readable verdict. Cookie names only, never values.
fn describe(check: &LoginCheck) -> String {
    let headline = match check.state {
        LoginState::LoggedIn => match &check.account {
            Some(account) => format!("{}: logged in as {account}", check.site),
            None => format!("{}: logged in", check.site),
        },
        LoginState::LoggedOut => format!("{}: not logged in", check.site),
        LoginState::Unknown => format!("{}: could not tell", check.site),
    };
    let mut lines = vec![headline];
    lines.push(format!(
        "  profile: {} ({}{})",
        check.profile,
        check.profile_dir.display(),
        if check.profile_exists {
            ""
        } else {
            ", not created yet"
        }
    ));
    if !check.session_cookies.is_empty() {
        lines.push(format!(
            "  session cookies present: {}",
            check.session_cookies.join(", ")
        ));
    }
    if !check.detail.is_empty() {
        lines.push(format!("  {}", check.detail));
    }
    if check.state == LoginState::LoggedOut {
        lines.push(format!("  to log in: scrapr login {}", check.site));
    }
    lines.join("\n")
}

fn print_check(check: &LoginCheck, json: bool) {
    if json {
        println!("{}", output::to_json(check, false));
    } else {
        println!("{}", describe(check));
    }
}

pub async fn login(g: &GlobalArgs, args: LoginArgs) -> Result<u8, CliError> {
    let ctx = load_context(g)?;
    let site = resolve_site(&args.site).map_err(|e| CliError::Usage(e.to_string()))?;
    let profile = ctx.config.browser.profile.clone();
    let engine = Scrapr::new(ctx.config, ctx.paths).await.map_err(setup)?;

    eprintln!("Opening Chrome at {}", site.login_url);
    eprintln!("  1. Log in to {} in that window, by hand.", site.key);
    match args.close_after {
        Some(secs) => eprintln!("  2. The window closes by itself after {secs} seconds."),
        None => eprintln!("  2. Close the window when you are done."),
    }
    eprintln!(
        "The session is saved in the browser profile `{profile}`. scrapr does not see or \
         store what you type."
    );

    eprintln!(
        "Many sites (LinkedIn, Instagram and Facebook among them) forbid automated reading in \
         their terms and may limit or close an account that does it. Whether to use yours is \
         your call."
    );

    let opened = engine
        .open_login_window(&site, args.close_after.map(Duration::from_secs))
        .await;
    let dir = match opened {
        Ok(dir) => dir,
        Err(e) => {
            engine.shutdown().await;
            return Err(setup(e));
        }
    };
    eprintln!("The window is closed. Profile: {}", dir.display());

    if args.no_check {
        engine.shutdown().await;
        return Ok(0);
    }
    let check = engine.check_login(&site).await;
    engine.shutdown().await;
    print_check(&check, false);
    Ok(check.state.exit_code() as u8)
}

pub async fn check(g: &GlobalArgs, args: CheckLoginArgs) -> Result<u8, CliError> {
    let ctx = load_context(g)?;
    let site = resolve_site(&args.site).map_err(|e| CliError::Usage(e.to_string()))?;
    let engine = Scrapr::new(ctx.config, ctx.paths).await.map_err(setup)?;
    let check = engine.check_login(&site).await;
    engine.shutdown().await;
    print_check(&check, args.json);
    Ok(check.state.exit_code() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample(state: LoginState) -> LoginCheck {
        LoginCheck {
            site: "reddit".into(),
            profile: "default".into(),
            profile_dir: PathBuf::from("/home/scrapr/profiles/default"),
            profile_exists: true,
            state,
            account: None,
            session_cookies: Vec::new(),
            detail: String::new(),
        }
    }

    #[test]
    fn a_logged_in_session_names_the_account() {
        let mut c = sample(LoginState::LoggedIn);
        c.account = Some("u/someone".into());
        c.session_cookies = vec!["reddit_session".into()];
        c.detail = "reddit confirmed the session".into();
        let text = describe(&c);
        assert!(text.starts_with("reddit: logged in as u/someone\n"));
        assert!(text.contains("session cookies present: reddit_session"));
        assert!(!text.contains("to log in"));
    }

    #[test]
    fn a_logged_out_session_says_how_to_log_in() {
        let text = describe(&sample(LoginState::LoggedOut));
        assert!(text.starts_with("reddit: not logged in\n"));
        assert!(text.ends_with("to log in: scrapr login reddit"));
    }

    #[test]
    fn an_unknown_state_is_not_reported_as_either() {
        let mut c = sample(LoginState::Unknown);
        c.detail = "reddit did not answer the session check".into();
        let text = describe(&c);
        assert!(text.starts_with("reddit: could not tell\n"));
        assert!(!text.contains("logged in"));
    }
}
