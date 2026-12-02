use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use site_server::admin::create_or_update_admin_user;
use site_server::backup::{backup_site, restore_site};
use site_server::config::AppConfig;
use site_server::db::{connect_and_migrate, connect_existing_no_migrate};
use site_server::importer::import_with_overwrite;
use site_server::{AppState, build_router};

#[derive(Parser)]
#[command(name = "site-server", about = "Personal website Rust server")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start the HTTP server (default)
    Serve,
    /// Import fixtures JSON + media directory idempotently into SQLite
    Import {
        #[arg(long)]
        fixtures: PathBuf,
        #[arg(long)]
        media_dir: PathBuf,
        /// Replace records with matching source IDs, including edits made in admin
        #[arg(long)]
        overwrite_existing: bool,
    },
    /// Create or update an admin user (Argon2id password hash)
    CreateAdmin {
        #[arg(long)]
        username: String,
        #[arg(long)]
        password: Option<String>,
    },
    /// Create an online consistent SQLite + media backup with SHA-256 manifest
    Backup {
        #[arg(long)]
        out: PathBuf,
    },
    /// Verify checksums and restore SQLite + media from a backup directory
    Restore {
        #[arg(long)]
        from: PathBuf,
    },
}

fn sqlite_file_path(database_url: &str) -> anyhow::Result<PathBuf> {
    let raw = database_url
        .strip_prefix("sqlite://")
        .map(|s| s.split('?').next().unwrap_or(s))
        .filter(|s| !s.is_empty() && *s != ":memory:")
        .ok_or_else(|| anyhow::anyhow!("DATABASE_URL must be a file-backed sqlite:// URL"))?;
    Ok(PathBuf::from(raw))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("site_server=info,tower_http=info")),
        )
        .init();

    let cli = Cli::parse();
    let config = AppConfig::from_env();
    let command = cli.command.unwrap_or(Command::Serve);

    if let Command::Restore { from } = command {
        let db_path = sqlite_file_path(&config.database_url)?;
        let report = restore_site(&from, &db_path, &config.media_dir).await?;
        tracing::info!(
            schema_version = report.schema_version,
            database_bytes = report.database_bytes,
            media_files = report.media_files_restored,
            "Restore complete and integrity verified"
        );
        return Ok(());
    }

    if let Command::Backup { out } = command {
        let db_path = sqlite_file_path(&config.database_url)?;
        if !db_path.is_file() {
            bail!(
                "Backup source database does not exist: {}",
                db_path.display()
            );
        }
        // Open existing DB without creating or running migrations
        let pool = connect_existing_no_migrate(&config.database_url, false).await?;
        let manifest = backup_site(&pool, &config.media_dir, &out).await?;
        tracing::info!(
            out = %out.display(),
            schema_version = manifest.schema_version,
            database_bytes = manifest.database.bytes,
            media_files = manifest.media_files.len(),
            "Backup complete"
        );
        pool.close().await;
        return Ok(());
    }

    // Ensure parent directory exists for SQLite file URLs
    if let Ok(db_path) = sqlite_file_path(&config.database_url)
        && let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let pool = connect_and_migrate(&config.database_url).await?;

    match command {
        Command::Restore { .. } | Command::Backup { .. } => unreachable!(),
        Command::Import {
            fixtures,
            media_dir,
            overwrite_existing,
        } => {
            let report = import_with_overwrite(
                &pool,
                &fixtures,
                &media_dir,
                &config.media_dir,
                overwrite_existing,
            )
            .await?;
            tracing::info!(
                media = report.media_upserted,
                posts = report.posts_upserted,
                pages = report.pages_upserted,
                books = report.books_upserted,
                tools = report.tools_upserted,
                bookmarks = report.bookmarks_upserted,
                photos = report.photos_upserted,
                "Fixture import complete"
            );
            pool.close().await;
            Ok(())
        }
        Command::CreateAdmin { username, password } => {
            let pass = password
                .or_else(|| std::env::var("ADMIN_PASSWORD").ok())
                .filter(|p| !p.is_empty());
            let Some(pass) = pass else {
                bail!("Provide --password or set ADMIN_PASSWORD environment variable");
            };
            let id = create_or_update_admin_user(&pool, &username, &pass).await?;
            tracing::info!(user_id = %id, username = %username, "Admin user ready");
            pool.close().await;
            Ok(())
        }
        Command::Serve => {
            let addr: SocketAddr = format!("{}:{}", config.host, config.port)
                .parse()
                .context("Invalid HOST:PORT")?;
            let state = Arc::new(AppState::new(config, pool.clone())?);
            let app = build_router(state);

            let listener = TcpListener::bind(addr).await?;
            tracing::info!("Listening on http://{}", addr);

            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await?;

            pool.close().await;
            tracing::info!("Server shut down cleanly");
            Ok(())
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
