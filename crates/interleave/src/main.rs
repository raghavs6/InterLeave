use clap::Parser;
use interleave::{Cli, Command};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => {
            let listener = interleave::bind(args.listen).await?;
            let (trace, events) = interleave::trace_channel();
            // The writer runs until every sender is dropped; shutdown comes in step 10.
            let _writer = interleave::spawn_writer(&args.trace, events)?;
            eprintln!("interleave: trace file {}", args.trace.display());
            interleave::serve(listener, args.upstream, trace).await?;
        }
    }
    Ok(())
}
