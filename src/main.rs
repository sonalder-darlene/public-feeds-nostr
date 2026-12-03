//! public-feeds-nostr: mirrors accounts archived on public-feeds.org to Nostr.

mod archive;
mod bot;
mod config;
mod render;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::net::TcpListener;

use crate::bot::App;
use crate::config::read_config;

const DEFAULT_PORT: u16 = 8787;

const USAGE: &str = "\
public-feeds-nostr: mirrors accounts archived on public-feeds.org to Nostr.

  public-feeds-nostr              keeps running: follows config.json and serves the
                                  settings page on http://127.0.0.1:8787
  public-feeds-nostr --once       one pass, then exit (for cron or a timer)
  public-feeds-nostr --dry-run    one pass that prints what would be published;
                                  sends and saves nothing
  --port 9000                     another port for the settings page
  --no-ui                         no settings page

config.json, secret.key and state.json are kept in the current folder, or in $BOT_DIR.
$BOT_SECRET (64 hex characters or an nsec) replaces secret.key.";

#[derive(Debug, PartialEq, Eq)]
struct Options {
    once: bool,
    dry_run: bool,
    ui: bool,
    port: u16,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(Options),
    Help,
    Version,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut options = Options { once: false, dry_run: false, ui: true, port: DEFAULT_PORT };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--once" => options.once = true,
            "--dry-run" => options.dry_run = true,
            "--no-ui" => options.ui = false,
            "--port" => {
                let port = args.next().and_then(|port| port.parse().ok()).filter(|port| *port != 0);
                options.port = port.ok_or("--port needs a number from 1 to 65535")?;
            }
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(Command::Run(options))
}

#[tokio::main]
async fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(Command::Run(options)) => options,
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(problem) => {
            eprintln!("{problem}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let dir =
        std::env::var_os("BOT_DIR").filter(|dir| !dir.is_empty()).map_or_else(|| PathBuf::from("."), PathBuf::from);
    let app = Arc::new(App::new(&dir, options.dry_run));

    if options.once || options.dry_run {
        return if once(&app).await { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if options.ui {
        match TcpListener::bind(("127.0.0.1", options.port)).await {
            Ok(listener) => {
                println!("Settings page: http://127.0.0.1:{}/", options.port);
                let app = Arc::clone(&app);
                tokio::spawn(async move {
                    if let Err(error) = ui::serve(app, listener).await {
                        println!("The settings page stopped: {error}");
                    }
                });
            }
            Err(error) => println!("No settings page: {error}"),
        }
    }
    app.forever().await
}

/// One pass with the saved settings; false when it could not be done or a profile failed.
async fn once(app: &App) -> bool {
    let config = match read_config(&app.paths.config) {
        Ok(Some(config)) => config,
        Ok(None) => {
            app.log.line("no config.json yet: start the bot without --once and open the settings page, or copy config.example.json");
            return false;
        }
        Err(error) => {
            app.log.line(format!("config.json: {error:#}"));
            return false;
        }
    };
    if config.paused && !app.dry_run {
        app.log.line("Paused in the settings: nothing checked, nothing sent.");
        return true;
    }
    app.pass(&config).await
}

/// A fresh, empty folder for one test.
#[cfg(test)]
pub(crate) fn test_dir(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let unique =
        format!("public-feeds-nostr-test-{}-{}-{name}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).expect("a temporary folder");
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(ToString::to_string))
    }

    #[test]
    fn without_options_the_bot_keeps_running_with_its_page() {
        assert_eq!(parse(&[]), Ok(Command::Run(Options { once: false, dry_run: false, ui: true, port: 8787 })));
    }

    #[test]
    fn options_are_read() {
        assert_eq!(
            parse(&["--once", "--no-ui", "--port", "9000"]),
            Ok(Command::Run(Options { once: true, dry_run: false, ui: false, port: 9000 }))
        );
        assert_eq!(
            parse(&["--dry-run"]),
            Ok(Command::Run(Options { once: false, dry_run: true, ui: true, port: 8787 }))
        );
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
    }

    #[test]
    fn a_wrong_option_is_refused() {
        assert!(parse(&["--every", "60"]).is_err());
        assert!(parse(&["--port"]).is_err());
        assert!(parse(&["--port", "0"]).is_err());
        assert!(parse(&["--port", "70000"]).is_err());
    }
}
