//! Binary entry point for client sign-in and Loco commands.

mod login;

use loco_rs::cli;
use migration::Migrator;
use yorishiro::App;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == "login") {
        return login::run(args).await;
    }
    // Register sqlite-vec before any SQLite connection opens: every CLI subcommand
    // (task, db, scheduler) can open a database without calling App::boot.
    yorishiro::db::register_sqlite_extensions();

    Ok(Box::pin(cli::main::<App, Migrator>()).await?)
}
