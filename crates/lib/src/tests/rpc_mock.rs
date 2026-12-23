use base64::{self, engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use solana_client::{
    client_error::Result as ClientResult,
    nonblocking::rpc_client::RpcClient,
    rpc_request::RpcRequest,
    rpc_sender::{RpcSender, RpcTransportStats},
};
use solana_rpc_client::mock_sender::{MockSender, MocksMap};
use solana_sdk::{account::Account, pubkey::Pubkey};
use std::{collections::HashMap, sync::Arc};

use crate::tests::account_mock::MintAccountMockBuilder;

pub const DEFAULT_LOCAL_RPC_URL: &str = "http://localhost:8899";

/// Builder for creating mock RPC clients with different responses
pub struct RpcMockBuilder {
    mocks: MocksMap,
}

impl Default for RpcMockBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcMockBuilder {
    pub fn new() -> Self {
        Self { mocks: MocksMap::default() }
    }

    pub fn with_account_info(mut self, account: &Account) -> Self {
        let encoded_data = STANDARD.encode(&account.data);
        self.mocks.insert(
            RpcRequest::GetAccountInfo,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "data": [encoded_data, "base64"],
                    "executable": account.executable,
                    "lamports": account.lamports,
                    "owner": account.owner.to_string(),
                    "rentEpoch": account.rent_epoch
                }
            }),
        );
        self
    }

    pub fn with_multiple_accounts_info(mut self, accounts: Vec<Option<Account>>) -> Self {
        let mut values = Vec::new();
        for account_opt in accounts {
            match account_opt {
                Some(account) => {
                    let encoded_data = STANDARD.encode(&account.data);
                    values.push(json!({
                        "data": [encoded_data, "base64"],
                        "executable": account.executable,
                        "lamports": account.lamports,
                        "owner": account.owner.to_string(),
                        "rentEpoch": account.rent_epoch
                    }));
                }
                None => {
                    values.push(json!(null));
                }
            }
        }

        self.mocks.insert(
            RpcRequest::GetMultipleAccounts,
            json!({
                "context": { "slot": 1 },
                "value": values
            }),
        );
        self
    }

    pub fn with_account_not_found(mut self) -> Self {
        self.mocks.insert(
            RpcRequest::GetAccountInfo,
            json!({
                "context": { "slot": 1 },
                "value": null
            }),
        );
        self
    }

    pub fn with_fee_estimate(mut self, fee: u64) -> Self {
        self.mocks.insert(
            RpcRequest::GetFeeForMessage,
            json!({
                "context": { "slot": 1 },
                "value": fee
            }),
        );
        self
    }

    pub fn with_mint_account(self, decimals: u8) -> Self {
        let mint_account = MintAccountMockBuilder::new()
            .with_decimals(decimals)
            .with_supply(1_000_000_000_000)
            .build();

        // Standalone get_mint uses getAccountInfo. Request pricing uses a batch.
        self.with_account_info(&mint_account).with_multiple_accounts_info(vec![Some(mint_account)])
    }

    pub fn with_custom_mock(mut self, request: RpcRequest, response: Value) -> Self {
        self.mocks.insert(request, response);
        self
    }

    pub fn with_custom_mocks(mut self, extra_mocks: HashMap<RpcRequest, Value>) -> Self {
        for (request, response) in extra_mocks {
            self.mocks.insert(request, response);
        }
        self
    }

    pub fn with_blockhash(mut self) -> Self {
        self.mocks.insert(
            RpcRequest::GetLatestBlockhash,
            json!({ "context": { "slot": 1 }, "value": { "blockhash": Pubkey::new_unique().to_string(), "lastValidBlockHeight": 1000 } }),
        );
        self
    }

    pub fn with_simulation(mut self) -> Self {
        self.mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": []
                }
            }),
        );
        self
    }

    pub fn with_epoch_info_mock(mut self) -> Self {
        self.mocks.insert(
            RpcRequest::GetEpochInfo,
            json!({
                "epoch": 100,
                "slotIndex": 1,
                "slotsInEpoch": 432000,
                "absoluteSlot": 432001,
                "blockHeight": 432001,
                "transactionCount": 1000000
            }),
        );
        self
    }

    pub fn with_send_transaction(mut self) -> Self {
        self.mocks.insert(
            RpcRequest::SendTransaction,
            json!("5j7s8Wmt6yZb8kWBBdyKVEE8Pk8z2yBV2bX4Ct4nnEzHrNmHbG8LNHKtPj8F3mJq1vE8Zk2sZf2RjNjVxNz8QdJZ")
        );
        self.mocks.insert(
            RpcRequest::GetSignatureStatuses,
            json!({
                "context": { "slot": 1 },
                "value": [
                    {
                        "slot": 1,
                        "confirmations": 0,
                        "err": null,
                        "status": { "Ok": null },
                        "confirmation_status": "finalized"
                    }
                ]
            }),
        );
        self
    }

    pub fn build_with_sequential_accounts(self, accounts: Vec<&Account>) -> Arc<RpcClient> {
        self.build_with_sequential_account_responses(accounts.into_iter().map(Some).collect())
    }

    /// Queue one single-key getMultipleAccounts response per lookup.
    pub fn build_with_sequential_account_responses(
        mut self,
        accounts: Vec<Option<&Account>>,
    ) -> Arc<RpcClient> {
        for account in accounts {
            self = self.with_multiple_accounts_info(vec![account.cloned()]);
        }
        self.build()
    }

    pub fn build_recording(self) -> (RpcClient, RpcCalls) {
        let calls = RpcCalls::default();
        let sender = RecordingSender {
            inner: MockSender::new_with_mocks_map(DEFAULT_LOCAL_RPC_URL, self.mocks),
            calls: calls.clone(),
        };
        (RpcClient::new_sender(sender, Default::default()), calls)
    }

    pub fn build(self) -> Arc<RpcClient> {
        Arc::new(RpcClient::new_mock_with_mocks_map(DEFAULT_LOCAL_RPC_URL, self.mocks))
    }
}

pub fn create_mock_rpc_client_with_account(account: &Account) -> Arc<RpcClient> {
    RpcMockBuilder::new().with_account_info(account).build()
}

pub fn create_mock_rpc_client_account_not_found() -> Arc<RpcClient> {
    RpcMockBuilder::new().with_account_not_found().build()
}

pub fn create_mock_rpc_client_with_mint(mint_decimals: u8) -> Arc<RpcClient> {
    RpcMockBuilder::new().with_mint_account(mint_decimals).build()
}

#[derive(Clone, Default)]
pub struct RpcCalls(Arc<parking_lot::Mutex<Vec<(RpcRequest, Value)>>>);

impl RpcCalls {
    pub fn count(&self, request: RpcRequest) -> usize {
        self.0.lock().iter().filter(|(method, _)| *method == request).count()
    }

    pub fn account_batches(&self) -> Vec<Vec<Pubkey>> {
        self.0
            .lock()
            .iter()
            .filter(|(method, _)| *method == RpcRequest::GetMultipleAccounts)
            .map(|(_, params)| {
                params[0]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|key| key.as_str().unwrap().parse().unwrap())
                    .collect()
            })
            .collect()
    }
}

struct RecordingSender {
    inner: MockSender,
    calls: RpcCalls,
}

#[async_trait::async_trait]
impl RpcSender for RecordingSender {
    async fn send(&self, request: RpcRequest, params: Value) -> ClientResult<Value> {
        self.calls.0.lock().push((request, params.clone()));
        self.inner.send(request, params).await
    }

    fn get_transport_stats(&self) -> RpcTransportStats {
        self.inner.get_transport_stats()
    }

    fn url(&self) -> String {
        self.inner.url()
    }
}
