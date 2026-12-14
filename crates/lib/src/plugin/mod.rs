use async_trait::async_trait;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;
use std::collections::HashSet;

use crate::{
    config::{Config, TransactionPluginType},
    error::KoraError,
    transaction::VersionedTransactionResolved,
};

mod plugin_create_account_only_via;
mod plugin_deploy_authority;
mod plugin_gas_swap;
mod plugin_starkraft;

use plugin_create_account_only_via::CreateAccountOnlyViaPlugin;
use plugin_deploy_authority::DeployAuthorityPlugin;
use plugin_gas_swap::GasSwapPlugin;
use plugin_starkraft::StarkraftPlugin;

#[derive(Debug, Clone, Copy)]
pub enum PluginExecutionContext {
    SignTransaction,
    SignAndSendTransaction,
    SignBundle,
    SignAndSendBundle,
}

impl PluginExecutionContext {
    pub(super) fn method_name(self) -> &'static str {
        match self {
            Self::SignTransaction => "signTransaction",
            Self::SignAndSendTransaction => "signAndSendTransaction",
            Self::SignBundle => "signBundle",
            Self::SignAndSendBundle => "signAndSendBundle",
        }
    }
}

#[async_trait]
trait TransactionPlugin: Send + Sync {
    async fn validate(
        &self,
        transaction: &VersionedTransactionResolved,
        _config: &Config,
        _rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        context: PluginExecutionContext,
    ) -> Result<(), KoraError>;

    /// Returns (errors, warnings) for this plugin's config requirements.
    /// Called at startup by the config validator.
    fn validate_config(&self, _config: &Config) -> (Vec<String>, Vec<String>) {
        (vec![], vec![])
    }

    async fn validate_config_onchain(
        &self,
        _config: &Config,
        _rpc_client: &RpcClient,
    ) -> Vec<String> {
        vec![]
    }
}

pub struct TransactionPluginRunner {
    plugins: Vec<Box<dyn TransactionPlugin>>,
}

impl TransactionPluginRunner {
    pub fn from_config(config: &Config) -> Self {
        let mut enabled = HashSet::new();
        let mut plugins: Vec<Box<dyn TransactionPlugin>> = Vec::new();

        // TODO: WasmPlugin — operators should be able to register custom plugins via a config
        // path (e.g. `plugins = [{type = "wasm", path = "my_plugin.wasm"}]`) without requiring a
        // Kora source change or new release. A WasmPlugin implementing TransactionPlugin would
        // load a .wasm module at startup and call it for each transaction. The migration is clean:
        // WasmPlugin sits alongside typed built-ins until we're ready to drop hardcoded dispatch.
        //
        //   pub struct WasmPlugin { engine: wasmtime::Engine, module: wasmtime::Module }
        //   impl TransactionPlugin for WasmPlugin { ... }
        //
        // TransactionPluginType would gain a `Wasm { path: PathBuf }` variant alongside GasSwap.
        for plugin in &config.kora.plugins.enabled {
            if !enabled.insert(plugin.clone()) {
                continue;
            }

            match plugin {
                TransactionPluginType::GasSwap => {
                    plugins.push(Box::new(GasSwapPlugin));
                }
                TransactionPluginType::DeployAuthority => {
                    plugins.push(Box::new(DeployAuthorityPlugin));
                }
                TransactionPluginType::CreateAccountOnlyVia => {
                    plugins.push(Box::new(CreateAccountOnlyViaPlugin));
                }
                TransactionPluginType::Starkraft => {
                    plugins.push(Box::new(StarkraftPlugin));
                }
            }
        }

        Self { plugins }
    }

    pub fn validate_config(config: &Config) -> (Vec<String>, Vec<String>) {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();

        for plugin in &Self::from_config(config).plugins {
            let (e, w) = plugin.validate_config(config);
            errors.extend(e);
            warnings.extend(w);
        }

        (errors, warnings)
    }

    pub async fn validate_config_onchain(config: &Config, rpc_client: &RpcClient) -> Vec<String> {
        let mut warnings = Vec::new();
        for plugin in &Self::from_config(config).plugins {
            warnings.extend(plugin.validate_config_onchain(config, rpc_client).await);
        }
        warnings
    }

    pub async fn run(
        &self,
        transaction: &VersionedTransactionResolved,
        config: &Config,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        context: PluginExecutionContext,
    ) -> Result<(), KoraError> {
        for plugin in &self.plugins {
            plugin.validate(transaction, config, rpc_client, fee_payer, context).await?;
        }

        Ok(())
    }
}
