mod failover;

use std::{sync::Arc, time::Duration};

use solana_client::nonblocking::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client::rpc_client::RpcClientConfig;

use crate::{config::RpcFailoverConfig, error::KoraError};

use failover::FailoverSender;

pub fn get_rpc_client(rpc_url: &str) -> Arc<RpcClient> {
    Arc::new(RpcClient::new_with_timeout_and_commitment(
        rpc_url.to_string(),
        Duration::from_secs(90),
        CommitmentConfig::confirmed(),
    ))
}

pub fn get_failover_rpc_client(
    rpc_urls: &[String],
    config: &RpcFailoverConfig,
) -> Result<Arc<RpcClient>, KoraError> {
    Ok(Arc::new(RpcClient::new_sender(
        FailoverSender::new(rpc_urls, config.into())?,
        RpcClientConfig::with_commitment(CommitmentConfig::confirmed()),
    )))
}
