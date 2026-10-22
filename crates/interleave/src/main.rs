use clap::Parser;
use interleave::{Cli, Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command {
        Command::Proxy(args) => {
            // Step 1 only parses flags. The relay comes in step 2.
            println!("listen={} upstream={}", args.listen, args.upstream);
        }
    }
    Ok(())
}
