use std::path::{Path, PathBuf};
use std::process;

use clap::Parser;
use typedpg::migrate::MigrationSource;
use typedpg_cli::lint::Target;
use typedpg_cli::{MigrateAction, connect, create_migration, run_migrate_action};
use typedpg_core::config::Config;
use typedpg_lint::report::Format;

/// Entry point for `cargo typedpg`.
///
/// When invoked as `cargo typedpg migrate run`, Cargo calls `cargo-typedpg typedpg migrate run`.
/// The outer `Typedpg` subcommand absorbs that injected `typedpg` token.
#[derive(Parser)]
#[command(name = "cargo", bin_name = "cargo", about = "typedpg database tools")]
struct Cli {
    #[command(subcommand)]
    command: CargoSubcommand,
}

#[derive(clap::Subcommand)]
enum CargoSubcommand {
    /// typedpg database tools
    Typedpg {
        #[command(subcommand)]
        command: Commands,
    },
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Run database migrations
    Migrate {
        #[command(subcommand)]
        action: MigrateAction,
    },
    /// Lint every `sql!` query and the database's migrations
    Lint {
        /// The crate's Cargo.toml (`./Cargo.toml` by default). With
        /// `--workspace` or `--package`, the workspace is the one it is in,
        /// as cargo finds it.
        #[arg(long)]
        manifest_path: Option<PathBuf>,
        /// Lint every member of the workspace that has typedpg
        /// configuration, building each distinct database once.
        #[arg(long)]
        workspace: bool,
        /// Lint only this member of the workspace (repeatable).
        #[arg(long = "package", short = 'p', value_name = "NAME")]
        packages: Vec<String>,
        /// How to print the report: `human`, `json` or `sarif`.
        #[arg(long, default_value = "human")]
        format: Format,
        /// The git ref of the code and migrations deployed now (e.g.
        /// `origin/main`): migrations identical to it skip the statement
        /// rules (the schema rules still report on the statements that
        /// created their objects), and `deployed_query_breakage` checks the
        /// queries of its code against the new migrations.
        #[arg(long, alias = "ignore-migrations-from")]
        previous_deployment: Option<String>,
        /// Apply the fixes of the findings that have one (the binding
        /// rules, and the SQL edits some query rules offer), then report
        /// what remains.
        #[arg(long)]
        fix: bool,
    },
}

fn main() {
    // Before the runtime starts its threads: it sets environment variables.
    typedpg_cli::load_dotenv();

    let cli = Cli::parse();

    let runtime = tokio::runtime::Runtime::new().unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        process::exit(1);
    });
    match runtime.block_on(run(cli)) {
        Ok(true) => {}
        Ok(false) => process::exit(1),
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    }
}

async fn run(cli: Cli) -> Result<bool, Box<dyn std::error::Error>> {
    let CargoSubcommand::Typedpg { command } = cli.command;
    match command {
        Commands::Migrate { action } => {
            handle_migrate(action).await?;
            Ok(true)
        }
        Commands::Lint {
            manifest_path,
            workspace,
            packages,
            format,
            previous_deployment,
            fix,
        } => {
            let target = if workspace || !packages.is_empty() {
                Target::Workspace {
                    manifest: manifest_path.as_deref(),
                    packages: &packages,
                }
            } else {
                Target::Crate(
                    manifest_path
                        .as_deref()
                        .unwrap_or(Path::new("./Cargo.toml")),
                )
            };
            match typedpg_cli::lint::run(target, format, previous_deployment.as_deref(), fix) {
                Ok(ok) => Ok(ok),
                Err(e) => {
                    eprintln!("error: {e}");
                    Ok(false)
                }
            }
        }
    }
}

async fn handle_migrate(action: MigrateAction) -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_cargo_toml(Path::new("./Cargo.toml"))?;
    // Relative to the current directory: an empty base keeps the configured
    // path as written ("./db", not "././db") in what the CLI prints.
    let migrations_dir = config.migrations_dir(Path::new(""));

    // Handle actions that don't require a database connection
    if let MigrateAction::Create { name } = &action {
        let (up_file, down_file) = create_migration(&migrations_dir, name)?;
        println!("Created {}", up_file.display());
        println!("Created {}", down_file.display());
        return Ok(());
    }

    // Actions below require a database connection
    let database_url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL environment variable must be set")?;

    let source = MigrationSource::from_dir(&migrations_dir)?;

    let mut client = connect(&database_url).await?;
    run_migrate_action(action, &mut client, &source, &config.migrations).await
}
