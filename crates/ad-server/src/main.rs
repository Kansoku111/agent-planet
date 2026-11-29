//! The launcher (the old server/index.js): one instance per data folder, the app window, and
//! shutting down.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ad_server::backend::BackendOptions;
use ad_server::claude::ClaudeOptions;
use ad_server::config::{self, AppPaths, Command, Options, UserFolders};
use ad_server::desktop::SystemDesktop;
use ad_server::instance::{Claim, Launch, ServerInfo, write_json};
use ad_server::server::{self, IDLE_EXIT_AFTER, ServerConfig};
use ad_server::{browser, code_stamp};
use anyhow::Context as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Claude Code's hooks run this executable with one of these names.
    if let [command] = args.as_slice()
        && ad_claude::hook_client::run(command)
    {
        return Ok(());
    }
    let env = |name: &str| std::env::var(name).ok();
    let exe = std::env::current_exe().context("cannot find this executable")?;
    match config::parse(&args, &env)? {
        Command::Help => println!("{}", config::HELP),
        Command::CodeStamp { web_dist } => println!("{}", code_stamp::code_stamp(&exe, &web_dist)),
        Command::Serve(options) => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .with_target(false)
                .init();
            config::assert_not_old_data(&options.home, &env)?;
            // Taken at startup: this is the code that runs, even if the files change later.
            let stamp = code_stamp::code_stamp(&exe, &options.web_dist);
            serve(options, stamp, exe).await?;
        }
    }
    Ok(())
}

async fn serve(options: Options, stamp: String, exe: PathBuf) -> anyhow::Result<()> {
    let paths = AppPaths::new(&options.home);
    let profile = paths.browser_profile.clone();
    let open = move |url: &str| browser::open_app_window(url, &profile);
    let launch = Launch {
        paths: &paths,
        code_stamp: &stamp,
        open_window: options.open_window.then_some(&open),
        poll: Duration::from_secs(10),
        lock_patience: Duration::from_secs(60),
    };
    let (lock, takeover) = match launch.claim().await? {
        Claim::Own { lock, takeover } => (lock, takeover),
        Claim::Defer => return Ok(()),
    };

    let listener = match &takeover {
        // The old instance's port may take a moment to free up.
        Some(old) => server::bind(old.port, 20).await?,
        None => server::bind(options.port, 1).await?,
    };
    let token = match &takeover {
        Some(old) => old.token.clone(),
        None => server::new_token()?,
    };
    if !options.web_dist.join("index.html").is_file() {
        tracing::warn!(
            "the UI is not built ({}): run `npm run build`",
            options.web_dist.display()
        );
    }
    let running = server::start(
        ServerConfig {
            paths: paths.clone(),
            web_dist: options.web_dist.clone(),
            dev: options.dev,
            code_stamp: stamp,
            token: token.clone(),
            backend: BackendOptions::default(),
            setup: None,
            desktop: Arc::new(SystemDesktop::new(paths.home.join("scripts"))),
            user: UserFolders::from_env(&|name| std::env::var(name).ok()),
            claude: ClaudeOptions::system(exe),
        },
        listener,
    )?;
    write_json(
        &paths.server_info,
        &ServerInfo {
            port: running.port,
            token: token.clone(),
            pid: std::process::id(),
        },
    )?;

    tracing::info!("data: {}", paths.home.display());
    if options.dev {
        tracing::info!(
            "dev UI: http://127.0.0.1:5173/?t={token} (set AGENT_DESK_PI_PORT={} for vite)",
            running.port
        );
    } else {
        tracing::info!("open: {}", running.url());
    }
    // After a takeover the old window reconnects on its own.
    let reconnects = takeover
        .as_ref()
        .is_some_and(|old| old.windows > 0 && old.port == running.port);
    if options.open_window && !reconnects {
        open(&running.url());
    }

    tokio::spawn(server::keep_lists_current(running.app.clone()));
    if !options.keep_alive {
        tokio::spawn(server::exit_when_idle(running.app.clone(), IDLE_EXIT_AFTER));
    }
    let shutdown = running.app.shutdown.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown.cancel();
        }
    });

    running.wait().await?;
    let _ = std::fs::remove_file(&paths.server_info);
    // Held through the last write to the data folder.
    drop(lock);
    Ok(())
}
