mod image;
mod kubernetes;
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
        /// Previous image reference or local release digest
        #[arg(long, required_unless_present = "deployment")]
        against: Option<String>,
        #[command(flatten)]
        kubernetes: Option<kubernetes::Target>,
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
            kubernetes,
            tag,
        } => {
            let report = match (against, kubernetes) {
                (Some(image), None) => release::plan(&cache, &release, &image, &tag)?,
                (None, Some(target)) => target.plan(&cache, &release, &tag)?,
                _ => return Err("choose one image or Kubernetes Deployment baseline".into()),
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_accepts_exactly_one_complete_baseline() {
        let base = ["modelpack", "plan", "release", "--tag", "localhost/demo:v2"];
        let workload = [
            "--context",
            "local",
            "--namespace",
            "demo",
            "--deployment",
            "iris",
            "--container",
            "classifier",
        ];
        let parse = |flags: &[&str]| Cli::try_parse_from(base.iter().chain(flags.iter())).is_ok();
        assert!(parse(&["--against", "localhost/demo:v1"]));
        assert!(parse(&workload));
        assert!(!parse(&[]));
        for omitted in 0..4 {
            let partial: Vec<_> = workload
                .chunks_exact(2)
                .enumerate()
                .filter(|(i, _)| *i != omitted)
                .flat_map(|(_, pair)| pair.iter().copied())
                .collect();
            assert!(!parse(&partial));
        }
        assert!(!parse(
            &[workload.as_slice(), &["--against", "localhost/demo:v1"]].concat()
        ));
    }
}
