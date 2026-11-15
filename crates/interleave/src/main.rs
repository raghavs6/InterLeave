use clap::Parser;
use interleave::{Cli, Command};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => {
            let listener = interleave::bind(args.listen).await?;
            let (trace, events) = interleave::trace_channel();
            // The writer runs until every sender is dropped; shutdown comes in step 11.
            let _writer = interleave::spawn_writer(&args.trace, events)?;
            eprintln!("interleave: trace file {}", args.trace.display());
            // Connection errors are for people: print each one to stderr (D-059).
            let (errors, mut failed) = interleave::error_channel();
            tokio::spawn(async move {
                while let Some(e) = failed.recv().await {
                    eprintln!("interleave: conn {} from {}: {}", e.conn, e.peer, e.error);
                }
            });
            let startup = args.startup_timeout;
            interleave::serve(listener, args.upstream, startup, trace, errors).await?;
        }
    }
    Ok(())
}
