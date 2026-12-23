mod cli;
mod commands;
mod models;
mod wasm;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Commands};
use commands::pack_compatible::{self, Mode};
use commands::{new, pack, repo, serve, verify};

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();

    match cli.command {
        Commands::Pack { path, expect_abi } => {
            pack::pack_plugin(path, cli::expected_abi(expect_abi)?)
        }
        Commands::PackCompatible {
            plugins,
            output,
            oldest_app_version,
            expect_abi,
            prune,
            dry_run,
        } => pack_compatible::pack_compatible(&pack_compatible::Request {
            plugins,
            oldest_app_version,
            expected_abi: cli::expected_abi(expect_abi)?,
            mode: match (dry_run, output) {
                (false, Some(output)) => Mode::Build { output, prune },
                _ => Mode::DryRun,
            },
        }),
        Commands::Verify { path, expect_abi } => {
            verify::verify_plugin(path, cli::expected_abi(expect_abi)?)
        }
        Commands::Repo {
            input,
            output,
            name,
            url,
            description,
            legacy_app_version,
        } => repo::build_repo(
            input,
            output,
            &name,
            &url,
            &description,
            legacy_app_version.as_ref(),
        ),
        Commands::Serve { path, port } => serve::serve_repo(path, port),
        Commands::New { name, plugin_type } => new::scaffold_plugin(&name, &plugin_type),
    }
}
