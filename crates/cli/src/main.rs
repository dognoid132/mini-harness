use clap::{Parser, Subcommand};

// subcommands
#[derive(Subcommand, Debug)]
enum Commands {
    Ask { prompt: String },
}

#[derive(Debug, Parser)]
#[command(name = "mini-harness", version, about = "a mini version of AI harness")]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Commands,
}

fn main() {
    let cli = Cli::parse();
    println!("{cli:?}");
}
