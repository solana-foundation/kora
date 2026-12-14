use std::{
    env,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use kora_deploy::{
    deploy, program_is_live, sanitize::sanitize_message, upgrade, DeployConfig, UpgradeConfig,
    UpgradeOutcome,
};
use reqwest::Url;
use solana_sdk::{
    pubkey::Pubkey,
    signature::{read_keypair_file, Keypair},
    signer::Signer,
};

#[derive(Parser)]
#[command(
    name = "kora-deploy",
    about = "Deploy or upgrade a Solana program on devnet via a Kora paymaster (no SOL required)."
)]
struct Args {
    /// Paymaster URL.
    #[arg(long, default_value = "https://deployer.devnet.solana.com")]
    kora_url: String,
    /// Solana RPC for reading on-chain state.
    #[arg(long, default_value = "https://api.devnet.solana.com")]
    rpc_url: String,
    /// Path to the program `.so` file.
    #[arg(long)]
    program_so: PathBuf,
    /// Arbitrary tag the paymaster buckets by for usage limits.
    /// Defaults to a per-invocation random ID so each run gets its own bucket.
    #[arg(long)]
    user_id: Option<String>,
    /// Wallet keypair that owns the program's upgrade rights. Defaults to
    /// ~/.config/solana/id.json when present. Without a wallet the program deploys
    /// as immutable through the paymaster.
    #[arg(long)]
    wallet: Option<PathBuf>,
    /// Existing program to upgrade. Omit to deploy a fresh program.
    #[arg(long)]
    program_id: Option<Pubkey>,
    #[arg(long, help = "Resume a previous deployment or upgrade from the local state file")]
    resume: bool,
    /// Custom path for the state file (defaults to current working directory).
    #[arg(long)]
    state_path: Option<PathBuf>,
    #[arg(
        long,
        hide = true,
        overrides_with = "no_cleanup_on_failure",
        help = "Close the buffer on failure (default). Pass --no-cleanup-on-failure to skip this."
    )]
    cleanup_on_failure: bool,
    #[arg(
        long,
        overrides_with = "cleanup_on_failure",
        help = "Do not close the buffer on failure, leaving it for --resume"
    )]
    no_cleanup_on_failure: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();
    let args = Args::parse();

    let user_id =
        args.user_id.clone().unwrap_or_else(|| format!("kora-deploy-{}", Keypair::new().pubkey()));
    let wallet = load_wallet(args.wallet.as_deref())?;

    if !args.program_so.exists() {
        bail!("program binary {} does not exist", args.program_so.display());
    }

    match args.program_id {
        Some(program) => {
            if !program_is_live(&args.rpc_url, &program).await? {
                bail!(
                    "program {program} is not live on-chain (never deployed or reaped); \
                     omit --program-id to deploy fresh"
                );
            }
            run_upgrade(&args, program, wallet.as_ref(), user_id).await
        }
        None => run_deploy(&args, wallet.as_ref(), user_id).await,
    }
}

async fn run_deploy(args: &Args, wallet: Option<&Keypair>, user_id: String) -> Result<()> {
    match wallet {
        Some(w) => println!("Registering {} as upgrade owner", w.pubkey()),
        None => {
            println!("No wallet provided; the program will be immutable through the paymaster")
        }
    }

    let state_path = match &args.state_path {
        Some(path) => path.clone(),
        None => env::current_dir()
            .context("resolving current working directory")?
            .join(".kora-deploy-state.json"),
    };
    let result = deploy(&DeployConfig {
        kora_url: &args.kora_url,
        rpc_url: &args.rpc_url,
        program_so: &args.program_so,
        user_id,
        wallet,
        resume: args.resume,
        cleanup_on_failure: !args.no_cleanup_on_failure,
        state_path,
    })
    .await?;

    println!();
    println!("Deployed via {}", sanitize_kora_url(&args.kora_url));
    println!("  paymaster:    {}", result.kora_pubkey);
    println!("  program:      {}", result.program);
    println!("  program_data: {}", result.program_data);
    println!();
    match wallet {
        Some(w) => println!(
            "Upgradeable by {}. To upgrade, rerun with --program-id {}.",
            w.pubkey(),
            result.program
        ),
        None => println!("Deployed without a wallet: not upgradeable."),
    }
    println!("The paymaster owns the on-chain upgrade authority. Programs idle 7+ days are");
    println!("closed automatically and the rent returns to the paymaster.");
    Ok(())
}

async fn run_upgrade(
    args: &Args,
    program: Pubkey,
    wallet: Option<&Keypair>,
    user_id: String,
) -> Result<()> {
    let wallet = wallet.ok_or_else(|| {
        anyhow!("upgrading {program} requires the wallet it was registered with (--wallet)")
    })?;
    println!("Upgrading {program} as {}", wallet.pubkey());

    let state_path = match &args.state_path {
        Some(path) => path.clone(),
        None => env::current_dir()
            .context("resolving current working directory")?
            .join(".kora-upgrade-state.json"),
    };
    let outcome = upgrade(&UpgradeConfig {
        kora_url: &args.kora_url,
        rpc_url: &args.rpc_url,
        program_so: &args.program_so,
        user_id,
        program,
        wallet,
        resume: args.resume,
        cleanup_on_failure: !args.no_cleanup_on_failure,
        state_path,
    })
    .await?;

    println!();
    match outcome {
        UpgradeOutcome::Submitted(sig) => {
            println!("Upgraded {program} via {}", sanitize_kora_url(&args.kora_url));
            println!("  signature: {sig}");
        }
        UpgradeOutcome::AlreadyUpToDate => {
            println!("Program already matches this binary; nothing to upload.");
        }
        UpgradeOutcome::AlreadyLanded => {
            println!(
                "Upgrade already landed on-chain (detected after resume); nothing more to submit."
            );
        }
    }
    Ok(())
}

fn resolve_default_wallet_path(
    get_env: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> Result<PathBuf> {
    let home = get_env("HOME")
        .or_else(|_| get_env("USERPROFILE"))
        .map_err(|_| anyhow!("neither HOME nor USERPROFILE is set; cannot locate default wallet (~/.config/solana/id.json)"))?;
    Ok(Path::new(&home).join(".config/solana/id.json"))
}

fn load_wallet(path: Option<&Path>) -> Result<Option<Keypair>> {
    let read =
        |p: &Path| read_keypair_file(p).map_err(|e| anyhow!("reading wallet {}: {e}", p.display()));
    match path {
        Some(p) => read(p).map(Some),
        None => {
            let default = resolve_default_wallet_path(|k| std::env::var(k))?;
            if default.exists() {
                read(&default).map(Some)
            } else {
                Ok(None)
            }
        }
    }
}

fn sanitize_kora_url(raw: &str) -> String {
    let trimmed = raw.trim();
    // Normalize via Url::parse and encode remaining `"` / whitespace (Url::parse leaves `"`
    // unencoded in hosts) so sanitize_message does not stop early at JSON/prose delimiters.
    let Ok(mut url) = Url::parse(trimmed) else {
        let encoded = trimmed.replace('"', "%22").replace(char::is_whitespace, "%20");
        return sanitize_message(&encoded);
    };
    if !url.username().is_empty() || url.password().is_some() {
        return "[REDACTED_URL]".to_string();
    }
    let has_suffix = url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || trimmed.ends_with('/');
    if matches!(url.scheme(), "http" | "https" | "ws" | "wss") && has_suffix {
        url.set_fragment(None);
        url.set_query(None);
        url.set_path("");
        return sanitize_message(&format!(
            "{}[REDACTED_PATH]",
            url.as_str().trim_end_matches('/').replace('"', "%22")
        ));
    }
    // Url::parse normalizes an empty path to "/", which would turn a public root URL
    // into "https://host[REDACTED_PATH]" unless the added trailing slash is trimmed.
    let normalized =
        if !trimmed.ends_with('/') { url.as_str().trim_end_matches('/') } else { url.as_str() };
    sanitize_message(&normalized.replace('"', "%22"))
}

fn init_logging() {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[cfg(test)]
mod tests {
    use super::sanitize_kora_url;

    #[test]
    fn test_sanitize_kora_url_percent_encodes_quotes_before_sanitizing() {
        assert_eq!(sanitize_kora_url(r#"https://u:p"w@host/x"#), "[REDACTED_URL]");
        assert_eq!(
            sanitize_kora_url(r#"https://host.com?api-key="SECRET"#),
            "https://host.com[REDACTED_PATH]"
        );
        assert_eq!(
            sanitize_kora_url("https://deployer.devnet.solana.com"),
            "https://deployer.devnet.solana.com"
        );
        assert_eq!(sanitize_kora_url("https://host/"), "https://host[REDACTED_PATH]");
        assert_eq!(sanitize_kora_url("https://host/ "), "https://host[REDACTED_PATH]");
        assert_eq!(sanitize_kora_url(r#"https://u:p"w@host:99999/x"#), "[REDACTED_URL]");
        assert_eq!(
            sanitize_kora_url(r#"https://host:99999/?api-key="SECRET"#),
            "https://host:99999[REDACTED_PATH]"
        );
        assert_eq!(
            sanitize_kora_url(r#"https://rpc"x.example.com/SECRET"#),
            "https://rpc%22x.example.com[REDACTED_PATH]"
        );
        assert_eq!(
            sanitize_kora_url(r#"https://rpc/"x.example.com/SECRET"#),
            "https://rpc[REDACTED_PATH]"
        );
        assert_eq!(sanitize_kora_url("https://u:p w@host:99999/x"), "[REDACTED_URL]");
        assert_eq!(
            sanitize_kora_url("https://host x.com/SECRET"),
            "https://host%20x.com[REDACTED_PATH]"
        );
        assert_eq!(
            sanitize_kora_url("https://host:99999/?api-key=foo SECRET"),
            "https://host:99999[REDACTED_PATH]"
        );
        assert_eq!(
            sanitize_kora_url("https://host.com/?api-key=SECRET!"),
            "https://host.com[REDACTED_PATH]"
        );
        assert_eq!(sanitize_kora_url("https://host.com/token'"), "https://host.com[REDACTED_PATH]");
        assert_eq!(sanitize_kora_url("https://u:p@host.com/secret)"), "[REDACTED_URL]");
    }
}
