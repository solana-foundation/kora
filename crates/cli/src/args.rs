use clap::Parser;

/// Global arguments used by all subcommands
#[derive(Debug, Parser)]
#[command(name = "kora")]
pub struct GlobalArgs {
    /// Solana RPC endpoint URL, or a comma-separated list tried in order (the first is the primary).
    /// URLs that contain a comma are not supported in the list.
    #[arg(long, env = "RPC_URL", default_value = "http://127.0.0.1:8899", value_delimiter = ',')]
    pub rpc_url: Vec<String>,

    /// Optional Solana WebSocket endpoint URL(s) for faster transaction confirmation,
    /// as a comma-separated list matching `--rpc-url` by position.
    /// Empty entries (e.g. `wss://primary,,wss://backup2`) fall back to HTTP polling when active.
    #[arg(long, env = "WSS_URL", value_delimiter = ',', hide_env_values = true)]
    pub wss_url: Vec<String>,

    /// Path to Kora configuration file (TOML format)
    #[arg(long, default_value = "kora.toml")]
    pub config: String,
}
