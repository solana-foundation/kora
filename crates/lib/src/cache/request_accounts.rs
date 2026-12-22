use super::CacheUtil;
use crate::{config::Config, error::KoraError};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{account::Account, pubkey::Pubkey};
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, OnceCell};

/// Fresh pre-transaction state for one request. A key mapped to None was missing
/// on chain. An absent key has never been fetched successfully.
#[derive(Default)]
pub(crate) struct RequestAccounts {
    fresh: Mutex<HashMap<Pubkey, Option<Arc<Account>>>>,
    epoch: OnceCell<u64>,
}

/// A caller's requested accounts. Cloning the handles leaves the account data
/// shared and releases the request lock before any validation or further RPCs.
#[derive(Default)]
pub(crate) struct AccountBatch(HashMap<Pubkey, Option<Arc<Account>>>);

impl AccountBatch {
    pub(crate) fn get(&self, key: &Pubkey) -> Result<Option<&Account>, KoraError> {
        self.0.get(key).map(Option::as_deref).ok_or_else(|| {
            KoraError::InternalServerError(format!("Account {key} was not requested"))
        })
    }

    pub(crate) fn require(&self, key: &Pubkey) -> Result<&Account, KoraError> {
        self.get(key)?.ok_or_else(|| KoraError::AccountNotFound(key.to_string()))
    }

    fn apply_cached(&mut self, keys: Vec<Pubkey>, cached: Vec<Option<Account>>) -> Vec<Pubkey> {
        keys.into_iter()
            .zip(cached)
            .filter_map(|(key, account)| {
                if let Some(account) = account {
                    self.0.insert(key, Some(Arc::new(account)));
                    None
                } else {
                    Some(key)
                }
            })
            .collect()
    }
}

impl RequestAccounts {
    /// Resolve unique keys in first-seen order, bypassing Redis. The underlying
    /// refresh handles the RPC's 100-key limit and checks each response length.
    pub(crate) async fn fetch(
        &self,
        config: &Config,
        rpc_client: &RpcClient,
        keys: &[Pubkey],
    ) -> Result<AccountBatch, KoraError> {
        self.load(config, rpc_client, keys, async |_| None).await
    }

    /// For callers like mint pricing that allow cached data. Redis hits are
    /// returned only in this batch and never enter the fresh request map.
    pub(crate) async fn fetch_allow_cached(
        &self,
        config: &Config,
        rpc_client: &RpcClient,
        keys: &[Pubkey],
    ) -> Result<AccountBatch, KoraError> {
        self.load(config, rpc_client, keys, async |misses| {
            let pool = CacheUtil::pool(config)?;
            let mut cached = vec![None; misses.len()];
            CacheUtil::read_cached_accounts(
                pool,
                misses,
                &mut cached,
                config.kora.cache.account_ttl,
            )
            .await;
            Some(cached)
        })
        .await
    }

    async fn load(
        &self,
        config: &Config,
        rpc_client: &RpcClient,
        keys: &[Pubkey],
        read_cached: impl AsyncFnOnce(&[Pubkey]) -> Option<Vec<Option<Account>>>,
    ) -> Result<AccountBatch, KoraError> {
        if keys.is_empty() {
            return Ok(AccountBatch::default());
        }

        let mut batch = AccountBatch::default();
        // Hold the request-local lock through the refresh so overlapping callers
        // cannot both start an RPC for the same key.
        let mut fresh = self.fresh.lock().await;
        let mut misses = Vec::new();
        for key in keys {
            batch.0.entry(*key).or_insert_with(|| match fresh.get(key) {
                Some(account) => account.clone(),
                None => {
                    misses.push(*key);
                    None
                }
            });
        }
        if misses.is_empty() {
            return Ok(batch);
        }
        if let Some(cached) = read_cached(&misses).await {
            misses = batch.apply_cached(misses, cached);
        }
        if !misses.is_empty() {
            let accounts =
                CacheUtil::refresh_multiple_accounts(config, rpc_client, &misses).await?;
            for (key, account) in misses.into_iter().zip(accounts) {
                let account = account.map(Arc::new);
                fresh.insert(key, account.clone());
                batch.0.insert(key, account);
            }
        }
        Ok(batch)
    }

    pub(crate) async fn epoch(&self, rpc_client: &RpcClient) -> Result<u64, KoraError> {
        self.epoch
            .get_or_try_init(|| async { Ok(rpc_client.get_epoch_info().await?.epoch) })
            .await
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        account_mock::MintAccountMockBuilder, config_mock::ConfigMockBuilder,
        rpc_mock::RpcMockBuilder,
    };
    use solana_client::rpc_request::RpcRequest;

    #[tokio::test]
    async fn epoch_retries_after_rpc_failure_and_caches_success() {
        let (rpc, calls) = RpcMockBuilder::new()
            .with_custom_mock(RpcRequest::GetEpochInfo, serde_json::Value::Null)
            .with_epoch_info_mock()
            .build_recording();
        let request = RequestAccounts::default();

        assert!(matches!(request.epoch(&rpc).await, Err(KoraError::RpcError(_))));
        assert_eq!(calls.count(RpcRequest::GetEpochInfo), 1);
        assert_eq!(request.epoch(&rpc).await.unwrap(), 100);
        assert_eq!(request.epoch(&rpc).await.unwrap(), 100);
        assert_eq!(calls.count(RpcRequest::GetEpochInfo), 2);
    }

    #[tokio::test]
    async fn empty_batch_returns_without_waiting_for_the_request_lock() {
        use futures::FutureExt;

        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let (rpc, calls) = RpcMockBuilder::new().build_recording();
        let request = RequestAccounts::default();
        let _guard = request.fresh.lock().await;

        let batch = request.fetch(&config, &rpc, &[]).now_or_never();
        assert!(batch.expect("empty fetch should be ready immediately").unwrap().0.is_empty());
        assert_eq!(calls.count(RpcRequest::GetMultipleAccounts), 0);
    }

    #[tokio::test]
    async fn deduplicates_before_chunking_and_reuses_positive_and_negative_results() {
        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let keys: Vec<_> = (0..201).map(|_| Pubkey::new_unique()).collect();
        let present = Account { lamports: 42, ..Account::default() };
        let (rpc, calls) = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![None; 100])
            .with_multiple_accounts_info(vec![Some(present.clone()); 100])
            .with_multiple_accounts_info(vec![None])
            .build_recording();
        let request = RequestAccounts::default();
        let duplicated: Vec<_> = keys.iter().flat_map(|key| [*key, *key]).collect();
        let batch = request.fetch(&config, &rpc, &duplicated).await.unwrap();
        assert_eq!(batch.get(&keys[99]).unwrap(), None);
        assert_eq!(batch.require(&keys[100]).unwrap(), &present);
        assert_eq!(batch.get(&keys[200]).unwrap(), None);
        let again = request.fetch(&config, &rpc, &[keys[200], keys[100], keys[0]]).await.unwrap();
        assert_eq!(again.require(&keys[100]).unwrap(), &present);
        assert_eq!(again.require(&keys[0]), Err(KoraError::AccountNotFound(keys[0].to_string())));
        assert_eq!(
            calls.account_batches(),
            [keys[..100].to_vec(), keys[100..200].to_vec(), vec![keys[200]]]
        );
    }

    #[tokio::test]
    async fn rpc_failures_are_not_cached_as_missing() {
        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let key = Pubkey::new_unique();
        let (rpc, calls) = RpcMockBuilder::new()
            .with_custom_mock(RpcRequest::GetMultipleAccounts, serde_json::Value::Null)
            .with_multiple_accounts_info(vec![])
            .with_multiple_accounts_info(vec![None])
            .build_recording();
        let request = RequestAccounts::default();
        for _ in 0..2 {
            assert!(matches!(
                request.fetch(&config, &rpc, &[key]).await,
                Err(KoraError::RpcError(_))
            ));
        }
        let batch = request.fetch(&config, &rpc, &[key]).await.unwrap();
        assert_eq!(batch.get(&key).unwrap(), None);
        assert!(matches!(batch.get(&Pubkey::new_unique()), Err(KoraError::InternalServerError(_))));
        assert_eq!(calls.account_batches(), vec![vec![key]; 3]);
    }

    #[tokio::test]
    async fn redis_mint_hit_stays_local_to_the_cache_permitted_batch() {
        let config = ConfigMockBuilder::new().with_cache_enabled(true).build();
        let mint = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        let stale = MintAccountMockBuilder::new().with_decimals(2).build_token2022();
        let fresh = MintAccountMockBuilder::new().with_decimals(6).build_token2022();
        let (rpc, calls) = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![None])
            .with_multiple_accounts_info(vec![Some(fresh.clone())])
            .build_recording();
        let request = RequestAccounts::default();
        // Simulate a Redis MGET with one hit and one miss.
        let priced = request
            .load(&config, &rpc, &[mint, other], async |keys| {
                assert_eq!(keys, [mint, other]);
                Some(vec![Some(stale.clone()), None])
            })
            .await
            .unwrap();
        assert_eq!(priced.require(&mint).unwrap(), &stale);
        assert_eq!(priced.get(&other).unwrap(), None);
        let checked = request.fetch(&config, &rpc, &[mint, other]).await.unwrap();
        assert_eq!(checked.require(&mint).unwrap(), &fresh);
        assert_eq!(checked.get(&other).unwrap(), None);
        let repriced = request.fetch_allow_cached(&config, &rpc, &[mint]).await.unwrap();
        assert_eq!(repriced.require(&mint).unwrap(), &fresh);
        assert_eq!(calls.account_batches(), [vec![other], vec![mint]]);
    }

    #[tokio::test]
    async fn overlapping_reads_share_a_request_but_new_requests_refresh() {
        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let keys = [Pubkey::new_unique(), Pubkey::new_unique()];
        let (rpc, calls) = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![None, None])
            .with_multiple_accounts_info(vec![Some(Account::default())])
            .build_recording();
        let request = RequestAccounts::default();
        let (a, b) = tokio::join!(
            request.fetch(&config, &rpc, &keys),
            request.fetch_allow_cached(&config, &rpc, &keys),
        );
        assert_eq!(a.unwrap().get(&keys[0]).unwrap(), None);
        assert_eq!(b.unwrap().get(&keys[0]).unwrap(), None);
        let next = RequestAccounts::default().fetch(&config, &rpc, &keys[..1]).await.unwrap();
        assert!(next.get(&keys[0]).unwrap().is_some());
        assert_eq!(calls.account_batches(), [keys.to_vec(), vec![keys[0]]]);
    }
}
