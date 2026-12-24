mod core;
mod tui;
mod rpc;

use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Path to start exploring from (positional alternative to --path)
    #[arg(value_name = "PATH", conflicts_with = "path")]
    path_arg: Option<PathBuf>,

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

    /// Authenticate with OneDrive using the device flow and save the token
    #[arg(long)]
    onedrive_auth: bool,

    /// Start local JSON-RPC server on 127.0.0.1:5000 (opt-in)
    #[arg(long, conflicts_with_all = ["ssh", "onedrive_auth"])]
    rpc: bool,

    /// SSH remote filer mode: connect to [user@]host[:port]
    #[arg(long, conflicts_with = "onedrive_auth")]
    ssh: Option<String>,

    /// Additional OpenSSH option as KEY=VALUE (repeatable, passed as -o)
    #[arg(long = "ssh-option", value_name = "KEY=VALUE", action = clap::ArgAction::Append)]
    ssh_option: Vec<String>,

    /// Additional raw ssh option token (repeatable, must start with '-')
    #[arg(long = "ssh-arg", value_name = "ARG", action = clap::ArgAction::Append, allow_hyphen_values = true)]
    ssh_arg: Vec<String>,

    /// Custom OpenSSH config file (passed as -F)
    #[arg(long = "ssh-config", value_name = "PATH")]
    ssh_config: Option<PathBuf>,

    /// SSH identity file (passed as -i)
    #[arg(long = "ssh-identity", value_name = "PATH")]
    ssh_identity: Option<PathBuf>,

    /// SSH jump host (passed as -J)
    #[arg(long = "ssh-jump", value_name = "DEST")]
    ssh_jump: Option<String>,
}

impl Args {
    fn start_path(&self) -> PathBuf {
        self.path_arg
            .clone()
            .unwrap_or_else(|| self.path.clone())
    }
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
    if let Some(ref log_path) = args.debug_log {
        init_logger(log_path.clone())?;
        log::debug!("Logger initialized");
    }

    if args.onedrive_auth {
        let config = core::config::Config::load(args.config.clone());
        let client_id = config
            .storage
            .onedrive
            .configured_client_id()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "OneDrive client_id is not configured. Set [storage.onedrive] client_id to your Azure AD application (client) ID in tmado.toml or the user config before running --onedrive-auth."
                )
            })?;
        let auth_client = core::onedrive::auth::create_client(
            client_id,
            &config.storage.onedrive.tenant_id,
            config.storage.onedrive.configured_redirect_uri(),
        )?;
        let token = match config.storage.onedrive.auth_method {
            core::config::OneDriveAuthMethod::DeviceFlow => core::onedrive::auth::authenticate_device_flow(&auth_client)
                .await
                .map_err(|error| {
                    log::error!("OneDrive device-flow authentication failed: {:#}", error);
                    error
                })?,
        };
        let token_path = core::onedrive::default_token_path()
            .ok_or_else(|| anyhow::anyhow!("Cannot determine OneDrive token path (set XDG_STATE_HOME or HOME)"))?;
        core::onedrive::save_token(&token_path, &token)?;
        println!(
            "OneDrive authentication succeeded. Token saved to {}\nOpen od:// in tmado to browse OneDrive for Business, SharePoint sites, and shared files (for example: tmado --path od://).",
            token_path.display()
        );
        return Ok(());
    }

    let ssh_cli = core::ssh::SshCliOptions {
        destination: args.ssh.clone(),
        options: args.ssh_option.clone(),
        args: args.ssh_arg.clone(),
        config_file: args.ssh_config.clone(),
        identity_file: args.ssh_identity.clone(),
        jump_host: args.ssh_jump.clone(),
    };
    let start_path = args.start_path();
    let ssh_start = ssh_cli.destination.is_some()
        || start_path.to_string_lossy().starts_with("ssh://");

    // The local RPC server is opt-in and is never exposed in SSH remote filer mode.
    if args.rpc {
        if ssh_start {
            anyhow::bail!("--rpc cannot be used with SSH remote filer mode");
        }
        tokio::spawn(async {
            if let Err(e) = rpc::start_server("127.0.0.1", 5000).await {
                log::error!("RPC server error: {:?}", e);
            }
        });
    }

    if let Err(e) = tui::run_tui(start_path, args.yes, args.config, ssh_cli).await {
        log::error!("Application error: {:?}", e);
        return Err(e);
    }
    
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn test_parse_onedrive_auth_flag() {
        let args = Args::try_parse_from(["tmado", "--onedrive-auth"]).unwrap();
        assert!(args.onedrive_auth);
        assert_eq!(args.start_path(), PathBuf::from("."));
    }

    #[test]
    fn test_parse_positional_path_and_conflict_with_option() {
        let args = Args::try_parse_from(["tmado", "/srv/data"]).unwrap();
        assert_eq!(args.start_path(), PathBuf::from("/srv/data"));
        let args = Args::try_parse_from(["tmado", "od://"]).unwrap();
        assert_eq!(args.start_path(), PathBuf::from("od://"));
        assert!(Args::try_parse_from(["tmado", "/srv/data", "--path", "/other"]).is_err());
    }

    #[test]
    fn test_parse_rpc_flag_is_opt_in_and_conflicts_with_ssh() {
        let args = Args::try_parse_from(["tmado"]).unwrap();
        assert!(!args.rpc);
        let args = Args::try_parse_from(["tmado", "--rpc"]).unwrap();
        assert!(args.rpc);
        assert!(Args::try_parse_from(["tmado", "--rpc", "--ssh", "host"]).is_err());
        assert!(Args::try_parse_from(["tmado", "--rpc", "--onedrive-auth"]).is_err());
    }

    #[test]
    fn test_parse_ssh_flags() {
        let args = Args::try_parse_from([
            "tmado",
            "--ssh",
            "alice@example.com:2222",
            "--ssh-option",
            "ProxyJump=bastion",
            "--ssh-option",
            "ConnectTimeout=5",
            "--ssh-arg",
            "-4",
            "--ssh-config",
            "/tmp/ssh_config",
            "--ssh-identity",
            "/tmp/key",
            "--ssh-jump",
            "jump",
            "--path",
            "/srv",
        ])
        .unwrap();
        assert_eq!(args.ssh.as_deref(), Some("alice@example.com:2222"));
        assert_eq!(args.ssh_option, vec!["ProxyJump=bastion", "ConnectTimeout=5"]);
        assert_eq!(args.ssh_arg, vec!["-4"]);
        assert_eq!(args.ssh_config, Some(PathBuf::from("/tmp/ssh_config")));
        assert_eq!(args.ssh_identity, Some(PathBuf::from("/tmp/key")));
        assert_eq!(args.ssh_jump.as_deref(), Some("jump"));
        assert_eq!(args.path, PathBuf::from("/srv"));
        assert!(Args::try_parse_from(["tmado", "--ssh", "host", "--onedrive-auth"]).is_err());
    }
}
