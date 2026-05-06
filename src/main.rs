mod core;
mod tui;
mod rpc;

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to start exploring from
    #[arg(short, long, default_value = ".")]
    path: PathBuf,

    /// Skip quit confirmation
    #[arg(short = 'y', long)]
    yes: bool,

    /// Specify config file path
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Path to output debug logs (only works in debug builds)
    #[arg(long)]
    debug_log: Option<PathBuf>,
}

#[cfg(debug_assertions)]
fn init_logger(path: PathBuf) -> anyhow::Result<()> {
    let file = std::fs::File::create(path)?;
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug"))
        .target(env_logger::Target::Pipe(Box::new(file)))
        .init();
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    
    #[cfg(debug_assertions)]
    if let Some(log_path) = args.debug_log {
        init_logger(log_path)?;
        log::debug!("Logger initialized");
    }

    // Start RPC server in background
    tokio::spawn(async {
        if let Err(e) = rpc::start_server("127.0.0.1", 5000).await {
            log::error!("RPC server error: {:?}", e);
        }
    });

    // We can pass these args down to run_tui
    if let Err(e) = tui::run_tui(args.path, args.yes, args.config).await {
        log::error!("Application error: {:?}", e);
        return Err(e);
    }
    
    Ok(())
}
