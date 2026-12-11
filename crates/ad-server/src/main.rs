//! The launcher (the old server/index.js): one instance per data folder, the app window, and
//! shutting down.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ad_server::backend::BackendOptions;
use ad_server::claude::ClaudeOptions;
use ad_server::config::{self, AppPaths, Command, Options, UserFolders};
use ad_server::desktop::SystemDesktop;
use ad_server::instance::{Claim, Launch, ServerInfo, write_json};
use ad_server::ops::OpsOptions;
use ad_server::ops::remote::RemoteOptions;
use ad_server::ops::update::{self, UpdateOptions, apply};
use ad_server::server::{self, IDLE_EXIT_AFTER, ServerConfig};
use ad_server::{browser, code_stamp};
use anyhow::Context as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Before any program is started: none of them may hold the pipes this one was given.
    browser::keep_std_handles_private();
    // Claude Code's hooks run this executable with one of these names.
    if let [command] = args.as_slice()
        && ad_claude::hook_client::run(command)
    {
        return Ok(());
    }
    let env = |name: &str| std::env::var(name).ok();
    if args.first().is_some_and(|arg| arg == "mcp") {
        serve_mcp(&args[1..], &env).await;
    }
    // What AgentPlanet.cmd and the shortcut run, and an update once it is in place.
    if args.first().is_some_and(|arg| arg == "launch") {
        std::process::exit(ad_server::ops::launch::run(&args[1..], &env).await);
    }
    // Run from a copy of the program, by the server that asked for an update or a restart.
    if let [command, plan] = args.as_slice()
        && command == "apply-update"
    {
        return apply::run(Path::new(plan)).await;
    }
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
                // Started by `launch`, it writes to launcher.log.
                .with_ansi(std::io::stdout().is_terminal())
                .init();
            config::assert_not_old_data(&options.home, &env)?;
            // Taken at startup: this is the code that runs, even if the files change later.
            let stamp = code_stamp::code_stamp(&exe, &options.web_dist);
            let ops = ops_options(&options, &args, &exe, &env);
            serve(options, ops, stamp, exe).await?;
        }
    }
    Ok(())
}

/// `mcp <name>`: a built-in MCP server on stdio. Only MCP messages go to stdout; logs go to
/// stderr.
async fn serve_mcp(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> ! {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    let served = async {
        if let Some(pair) = args.windows(2).find(|pair| pair[0] == "--home") {
            config::assert_not_old_data(Path::new(&pair[1]), env)?;
        }
        ad_builtin_mcp::command::run(args).await
    };
    let code = served.await.unwrap_or_else(|error| {
        eprintln!("{error:#}");
        2
    });
    // Tokio cannot interrupt its read of stdin: returning would wait for the client to close it.
    std::process::exit(code)
}

/// The user's services: Tailscale, their Claude Code and agy, and this program for updates.
fn ops_options(
    options: &Options,
    args: &[String],
    exe: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> OpsOptions {
    let mut remote = RemoteOptions::system(options.remote_port);
    remote.addresses = options.remote_addresses.clone();
    OpsOptions {
        remote,
        update: UpdateOptions {
            program: Some(exe.to_path_buf()),
            args: args.to_vec(),
            repository: env(update::release::REPOSITORY_ENV),
            default_repository: Some(update::release::DEFAULT_REPOSITORY.to_string()),
            claude: Some(ClaudeOptions::system(exe.to_path_buf())),
            source: ad_server::ops::source::source_run(&options.home, exe),
            cargo: env(update::CARGO_ENV)
                .filter(|value| !value.is_empty())
                .map_or_else(|| PathBuf::from("cargo"), PathBuf::from),
            ..UpdateOptions::default()
        },
        ..OpsOptions::default()
    }
}

/// What reaches out on its own. Started here, so that no test does it.
fn start_background(running: &server::Running) {
    let app = running.app.clone();
    tokio::spawn(async move {
        let closing = app.shutdown.child_token();
        app.ops.update.keep_checking(closing).await;
    });
    let app = running.app.clone();
    tokio::spawn(async move { app.ops.usage.read_cost_at_startup().await });
    if running.app.backend.settings.get().remote_access {
        let app = running.app.clone();
        tokio::spawn(async move {
            if let Err(error) = app.ops.remote.start().await {
                tracing::warn!("cannot start remote access: {error:#}");
            }
        });
    }
}

async fn serve(
    options: Options,
    ops: OpsOptions,
    stamp: String,
    exe: PathBuf,
) -> anyhow::Result<()> {
    let paths = AppPaths::new(&options.home);
    // The window uses a profile folder of its own name, which gives it a taskbar ID apart from the
    // old app's (src/browser.rs).
    let home = paths.home.clone();
    let open = move |url: &str| {
        let profile = browser::app_profile(&home);
        browser::open_app_window(url, &profile, browser::dark_window(&home));
    };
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
    // A restart or an update leaves its port and token; good once.
    let handoff = apply::take_handoff(&paths.home);
    let cut = update::resume::take(&paths.home, handoff.is_some());
    let takeover = takeover.or(handoff);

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
            ops,
            claude: ClaudeOptions::system(exe),
        },
        listener,
    )?;
    running
        .app
        .builtin_mcp
        .enable(std::env::current_exe().context("cannot find this executable")?);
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
        let url = format!("http://127.0.0.1:5173/?t={token}");
        tracing::info!(
            "dev UI: {} (set AGENT_PLANET_PORT={} for vite)",
            server::logged_url(&url),
            running.port
        );
    } else {
        tracing::info!("open: {}", server::logged_url(&running.url()));
    }
    // After a takeover the old window reconnects on its own.
    let reconnects = takeover
        .as_ref()
        .is_some_and(|old| old.windows > 0 && old.port == running.port);
    if options.open_window && !reconnects {
        open(&running.url());
    }

    tokio::spawn(server::keep_lists_current(running.app.clone()));
    start_background(&running);
    tokio::spawn(update::resume::continue_all(running.app.clone(), cut));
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
