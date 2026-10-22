use clap::Parser;
use interleave::{Cli, Command};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => {
            let listener = interleave::bind(args.listen).await?;
            interleave::serve(listener, args.upstream).await?;
        }
    }
    Ok(())
}
