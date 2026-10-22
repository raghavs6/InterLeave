use clap::Parser;
use interleave::{Cli, Command};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => interleave::run_proxy(args.listen, args.upstream).await?,
    }
    Ok(())
}
