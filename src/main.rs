mod image;
mod pack;
mod registry;
mod release;
mod store;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Content-addressed build cache
    #[arg(long, global = true, default_value = ".modelpack")]
    cache: PathBuf,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Assemble a runnable local OCI image layout and print its manifest digest
    Build {
        #[arg(long, default_value = "modelpack.toml")]
        file: PathBuf,
    },
    /// Compare image contents and estimate missing bytes at the destination
    Plan {
        release: String,
        #[arg(long)]
        against: String,
        #[arg(long)]
        tag: String,
    },
    /// Publish exactly the cached manifest and its referenced content
    Push {
        release: String,
        #[arg(long)]
        tag: String,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let cache = store::Store::new(cli.cache)?;
    match cli.command {
        Action::Build { file } => println!("{}", image::build(&cache, &file)?),
        Action::Plan {
            release,
            against,
            tag,
        } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&release::plan(&cache, &release, &against, &tag)?)?
            );
        }
        Action::Push { release, tag } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&release::push(&cache, &release, &tag)?)?
            );
        }
    }
    Ok(())
}

fn main() {
    if let Err(err) = run() {
        eprintln!("modelpack: {err}");
        std::process::exit(1);
    }
}
