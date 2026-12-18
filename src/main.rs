mod auth;
mod db;
mod git;
mod progress;
mod scanner;
mod web;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use clap::Parser;
use rusqlite::Connection;
use tera::Tera;

#[derive(Parser)]
#[command(
    name = "githoarder",
    version,
    about = "Mirror git repositories on an interval and bundle a backup whenever a force-push is detected."
)]
struct Cli {
    /// Directory where `git bundle` backups are written when a force-push is detected.
    #[arg(long)]
    backups_dir: PathBuf,

    /// Directory holding the SQLite database and the local clones.
    #[arg(long, default_value = "data")]
    data_dir: PathBuf,

    /// Address the web server binds to.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Port the web server binds to.
    #[arg(long, default_value_t = 3000)]
    port: u16,
}

#[derive(Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub repos_dir: PathBuf,
    pub backups_dir: PathBuf,
}

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Mutex<Connection>>,
    pub config: Config,
    pub tera: Arc<Tera>,
    /// Signals repo state changes to connected websocket clients.
    pub events: tokio::sync::broadcast::Sender<()>,
    /// Live progress samples for running syncs.
    pub progress: progress::Hub,
    /// Ids of repos with a sync in flight; overlap would race on the clone.
    pub sync_locks: Arc<Mutex<std::collections::HashSet<i64>>>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cli = Cli::parse();

    let data_dir = make_absolute(cli.data_dir);
    let backups_dir = make_absolute(cli.backups_dir);
    let repos_dir = data_dir.join("repos");

    std::fs::create_dir_all(&data_dir)?;
    std::fs::create_dir_all(&repos_dir)?;
    std::fs::create_dir_all(&backups_dir)?;

    let conn = Connection::open(data_dir.join("githoarder.db"))?;
    db::init(&conn)?;

    let (events, _) = tokio::sync::broadcast::channel(128);
    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        config: Config {
            data_dir,
            repos_dir,
            backups_dir,
        },
        tera: Arc::new(build_tera()),
        events,
        progress: progress::Hub::default(),
        sync_locks: Arc::new(Mutex::new(std::collections::HashSet::new())),
    };

    scanner::spawn(state.clone());

    println!("  data dir    : {}", state.config.data_dir.display());
    println!("  backups dir : {}", state.config.backups_dir.display());

    let app = web::router(state);
    let listener = tokio::net::TcpListener::bind((cli.host.as_str(), cli.port)).await?;
    let addr = listener.local_addr()?;
    println!("GitHoarder listening on http://{addr}");

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    Ok(())
}

/// Resolve a possibly-relative path against the current working directory so
/// clone/backup paths stay stable regardless of later cwd changes.
fn make_absolute(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path,
        }
    }
}

/// Icon SVG files under templates/icons/, embedded into the binary. To add an
/// icon: drop it in, list it here, add a component to templates/icons.html.
const ICON_TEMPLATES: &[(&str, &str)] = &[
    ("icons/arrow-right.svg", include_str!("../templates/icons/arrow-right.svg")),
    ("icons/circle-alert.svg", include_str!("../templates/icons/circle-alert.svg")),
    ("icons/circle-check.svg", include_str!("../templates/icons/circle-check.svg")),
    ("icons/download.svg", include_str!("../templates/icons/download.svg")),
    ("icons/eye-off.svg", include_str!("../templates/icons/eye-off.svg")),
    ("icons/eye.svg", include_str!("../templates/icons/eye.svg")),
    ("icons/git-branch.svg", include_str!("../templates/icons/git-branch.svg")),
    ("icons/github.svg", include_str!("../templates/icons/github.svg")),
    ("icons/info.svg", include_str!("../templates/icons/info.svg")),
    ("icons/key.svg", include_str!("../templates/icons/key.svg")),
    ("icons/lock.svg", include_str!("../templates/icons/lock.svg")),
    ("icons/log-out.svg", include_str!("../templates/icons/log-out.svg")),
    ("icons/moon.svg", include_str!("../templates/icons/moon.svg")),
    ("icons/package.svg", include_str!("../templates/icons/package.svg")),
    ("icons/pencil.svg", include_str!("../templates/icons/pencil.svg")),
    ("icons/plus.svg", include_str!("../templates/icons/plus.svg")),
    ("icons/rotate-cw.svg", include_str!("../templates/icons/rotate-cw.svg")),
    ("icons/safe-icon.svg", include_str!("../templates/icons/safe-icon.svg")),
    ("icons/sun.svg", include_str!("../templates/icons/sun.svg")),
    ("icons/trash-2.svg", include_str!("../templates/icons/trash-2.svg")),
    ("icons/user.svg", include_str!("../templates/icons/user.svg")),
    ("icons/users.svg", include_str!("../templates/icons/users.svg")),
    ("icons/x.svg", include_str!("../templates/icons/x.svg")),
];

/// Load every Tera template, embedded into the binary at compile time.
fn build_tera() -> Tera {
    let mut tera = Tera::new();
    // Icon files first, before the pages that include them.
    for (name, svg) in ICON_TEMPLATES {
        tera.add_raw_template(name, svg)
            .unwrap_or_else(|e| panic!("{name} must parse: {e}"));
    }
    // Registry after the icon files, before the pages that call it.
    tera.add_raw_template("icons.html", include_str!("../templates/icons.html"))
        .expect("icons.html must parse");
    tera.add_raw_template("alerts.html", include_str!("../templates/alerts.html"))
        .expect("alerts.html must parse");
    // Toast behaviour script; registered before the layouts that include it.
    tera.add_raw_template(
        "partials/toasts.html",
        include_str!("../templates/partials/toasts.html"),
    )
    .expect("partials/toasts.html must parse");
    tera.add_raw_template("base.html", include_str!("../templates/base.html"))
        .expect("base.html must parse");
    // Tera validates the parent chain at registration time.
    tera.add_raw_template(
        "settings_base.html",
        include_str!("../templates/settings_base.html"),
    )
    .expect("settings_base.html must parse");
    tera.add_raw_template("auth_base.html", include_str!("../templates/auth_base.html"))
        .expect("auth_base.html must parse");
    tera.add_raw_template("login.html", include_str!("../templates/login.html"))
        .expect("login.html must parse");
    tera.add_raw_template("register.html", include_str!("../templates/register.html"))
        .expect("register.html must parse");
    // Live-rendered fragments; registered before the pages that include them.
    tera.add_raw_template(
        "partials/repo_status_chip.html",
        include_str!("../templates/partials/repo_status_chip.html"),
    )
    .expect("partials/repo_status_chip.html must parse");
    tera.add_raw_template(
        "partials/repo_branch_chip.html",
        include_str!("../templates/partials/repo_branch_chip.html"),
    )
    .expect("partials/repo_branch_chip.html must parse");
    tera.add_raw_template(
        "partials/dashboard_live.html",
        include_str!("../templates/partials/dashboard_live.html"),
    )
    .expect("partials/dashboard_live.html must parse");
    tera.add_raw_template(
        "partials/repo_live.html",
        include_str!("../templates/partials/repo_live.html"),
    )
    .expect("partials/repo_live.html must parse");
    tera.add_raw_template("dashboard.html", include_str!("../templates/dashboard.html"))
        .expect("dashboard.html must parse");
    tera.add_raw_template(
        "admin_users.html",
        include_str!("../templates/admin_users.html"),
    )
    .expect("admin_users.html must parse");
    tera.add_raw_template("repo.html", include_str!("../templates/repo.html"))
        .expect("repo.html must parse");
    tera.add_raw_template("account.html", include_str!("../templates/account.html"))
        .expect("account.html must parse");
    tera.add_raw_template("credentials.html", include_str!("../templates/credentials.html"))
        .expect("credentials.html must parse");
    tera
}
