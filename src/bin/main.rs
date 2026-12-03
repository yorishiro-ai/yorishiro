//! Binary entry point: registers the SQLite extensions, then hands over to the Loco CLI.

use loco_rs::cli;
use migration::Migrator;
use yorishiro::App;

#[tokio::main]
async fn main() -> loco_rs::Result<()> {
    // Register sqlite-vec before any SQLite connection opens: every CLI subcommand
    // (task, db, scheduler) can open a database without calling App::boot.
    yorishiro::db::register_sqlite_extensions();

    Box::pin(cli::main::<App, Migrator>()).await
}
