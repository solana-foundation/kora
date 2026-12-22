use deadpool_redis::{Pool, Runtime};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use solana_client::{nonblocking::rpc_client::RpcClient, rpc_request::MAX_MULTIPLE_ACCOUNTS};
use solana_commitment_config::CommitmentConfig;
use solana_sdk::{account::Account, hash::Hash, pubkey::Pubkey};
use std::{collections::HashMap, str::FromStr, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OnceCell};

use crate::{
    config::Config,
    error::KoraError,
    oracle::{PriceSource, RetryingPriceOracle, TokenPrice},
    sanitize_error,
};

#[cfg(not(test))]
use crate::oracle::get_price_oracle;
#[cfg(not(test))]
use crate::state::get_config;

#[cfg(test)]
use crate::tests::config_mock::mock_state::get_config;
#[cfg(test)]
use crate::tests::oracle_mock::get_price_oracle;

mod request_accounts;
pub(crate) use request_accounts::{AccountBatch, RequestAccounts};

const ACCOUNT_CACHE_KEY: &str = "account";
const BLOCKHASH_CACHE_KEY: &str = "kora:blockhash";
const PRICE_CACHE_KEY_PREFIX: &str = "kora:price";
/// TTL for cached blockhash in seconds. Blockhashes are valid for ~60s,
/// but we use a short TTL to keep the hash fresh.
const BLOCKHASH_TTL: u64 = 5;
/// Number of retries for the underlying price oracle on cache misses.
const PRICE_ORACLE_MAX_RETRIES: u32 = 3;
/// Base delay for the price oracle retry loop.
const PRICE_ORACLE_BASE_DELAY: Duration = Duration::from_secs(1);

static CACHE_POOL: OnceCell<Option<Pool>> = OnceCell::const_new();
static CLUSTER_NAMESPACE: OnceCell<String> = OnceCell::const_new();

/// Process-wide price oracle. Held as an `Arc` so the inner `reqwest::Client`
/// (and its connection pool) is reused across all cache misses instead of
/// being rebuilt per request.
static PRICE_ORACLE: OnceCell<(PriceSource, Arc<RetryingPriceOracle>)> = OnceCell::const_new();

/// Per-mint locks used to coalesce concurrent oracle fetches for the same
/// price key (singleflight). Without this, a TTL expiry under load triggers
/// N parallel Jupiter requests for the same mint instead of one.
///
/// The map grows by one entry per distinct mint ever queried. In practice the
/// set is bounded by `allowed_tokens` / `allowed_spl_paid_tokens`, so we
/// don't bother evicting entries.
static PRICE_FETCH_LOCKS: OnceCell<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceCell::const_new();

#[derive(Debug, Clone, Copy)]
struct PriceFreshness {
    min_block_id: Option<u64>,
    max_age_secs: u64,
    now: i64,
}

/// Cached account data with metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAccount {
    pub account: Account,
    pub cached_at: i64, // Unix timestamp
}

/// Cache utility for Solana RPC calls
pub struct CacheUtil;

impl CacheUtil {
    /// Initialize the cache pool based on configuration
    pub async fn init(rpc_client: &RpcClient) -> Result<(), KoraError> {
        let config = get_config()?;

        #[allow(clippy::needless_borrow)]
        let pool = if CacheUtil::is_cache_enabled(&config) {
            let redis_url = config.kora.cache.resolved_url().ok_or(KoraError::ConfigError(
                "Redis URL is required when cache is enabled. Set the url in config or the \
                 KORA_REDIS_URL environment variable."
                    .to_string(),
            ))?;

            let cfg = deadpool_redis::Config::from_url(&redis_url);
            let pool = cfg.create_pool(Some(Runtime::Tokio1)).map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Failed to create cache pool: {}",
                    sanitize_error!(e)
                ))
            })?;

            let mut conn = pool.get().await.map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Failed to connect to cache: {}",
                    sanitize_error!(e)
                ))
            })?;

            let _: Option<String> = conn.get("__connection_test__").await.map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Cache connection test failed: {}",
                    sanitize_error!(e)
                ))
            })?;

            let genesis_hash = rpc_client.get_genesis_hash().await.map_err(|e| {
                KoraError::RpcError(format!(
                    "Failed to fetch genesis hash for cache namespace: {}",
                    sanitize_error!(e)
                ))
            })?;
            CLUSTER_NAMESPACE.set(genesis_hash.to_string()).map_err(|_| {
                KoraError::InternalServerError("Cache namespace already initialized".to_string())
            })?;

            log::info!("Cache initialized successfully");

            Some(pool)
        } else {
            log::info!("Cache disabled or no URL configured");
            None
        };

        CACHE_POOL.set(pool).map_err(|_| {
            KoraError::InternalServerError("Cache pool already initialized".to_string())
        })?;

        Ok(())
    }

    async fn get_connection(pool: &Pool) -> Result<deadpool_redis::Connection, KoraError> {
        pool.get().await.map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to get cache connection: {}",
                sanitize_error!(e)
            ))
        })
    }

    fn cluster_key(cluster: Option<&str>, key: String) -> String {
        match cluster {
            Some(cluster) => format!("{cluster}:{key}"),
            None => key,
        }
    }

    fn namespaced(key: String) -> String {
        Self::cluster_key(CLUSTER_NAMESPACE.get().map(String::as_str), key)
    }

    fn get_account_key(pubkey: &Pubkey) -> String {
        Self::namespaced(format!("{ACCOUNT_CACHE_KEY}:{pubkey}"))
    }

    /// Get account directly from RPC (bypassing cache)
    async fn get_account_from_rpc(
        rpc_client: &RpcClient,
        pubkey: &Pubkey,
    ) -> Result<Account, KoraError> {
        rpc_client.get_account(pubkey).await.map_err(|e| match KoraError::from(e) {
            KoraError::AccountNotFound(_) => KoraError::AccountNotFound(pubkey.to_string()),
            other_error => other_error,
        })
    }

    async fn get_from_cache(pool: &Pool, key: &str) -> Result<Option<CachedAccount>, KoraError> {
        let mut conn = Self::get_connection(pool).await?;

        let cached_data: Option<String> = conn.get(key).await.map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to get from cache: {}",
                sanitize_error!(e)
            ))
        })?;

        match cached_data {
            Some(data) => {
                let cached_account: CachedAccount = serde_json::from_str(&data).map_err(|e| {
                    KoraError::InternalServerError(format!(
                        "Failed to deserialize cached data: {e}"
                    ))
                })?;
                Ok(Some(cached_account))
            }
            None => Ok(None),
        }
    }

    async fn get_account_from_rpc_and_cache(
        rpc_client: &RpcClient,
        pubkey: &Pubkey,
        pool: &Pool,
        ttl: u64,
    ) -> Result<Account, KoraError> {
        let account = Self::get_account_from_rpc(rpc_client, pubkey).await?;

        let cache_key = Self::get_account_key(pubkey);
        let cached_account =
            CachedAccount { account: account.clone(), cached_at: chrono::Utc::now().timestamp() };

        if let Err(e) = Self::set_in_cache(pool, &cache_key, &cached_account, ttl).await {
            log::warn!("Failed to cache account {pubkey}: {e}");
            // Don't fail the request if caching fails
        }

        Ok(account)
    }

    async fn set_in_cache(
        pool: &Pool,
        key: &str,
        data: &CachedAccount,
        ttl_seconds: u64,
    ) -> Result<(), KoraError> {
        let mut conn = Self::get_connection(pool).await?;

        let serialized = serde_json::to_string(data).map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to serialize cache data: {}",
                sanitize_error!(e)
            ))
        })?;

        conn.set_ex::<_, _, ()>(key, serialized, ttl_seconds).await.map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to set cache data: {}",
                sanitize_error!(e)
            ))
        })?;

        Ok(())
    }

    fn is_cache_enabled(config: &Config) -> bool {
        config.kora.cache.enabled && config.kora.cache.resolved_url().is_some()
    }

    fn pool(config: &Config) -> Option<&'static Pool> {
        if !Self::is_cache_enabled(config) {
            return None;
        }
        CACHE_POOL.get()?.as_ref()
    }

    pub async fn get_account(
        config: &Config,
        rpc_client: &RpcClient,
        pubkey: &Pubkey,
        force_refresh: bool,
    ) -> Result<Account, KoraError> {
        let Some(pool) = Self::pool(config) else {
            return Self::get_account_from_rpc(rpc_client, pubkey).await;
        };

        if force_refresh {
            return Self::get_account_from_rpc_and_cache(
                rpc_client,
                pubkey,
                pool,
                config.kora.cache.account_ttl,
            )
            .await;
        }

        let cache_key = Self::get_account_key(pubkey);

        if let Ok(Some(cached_account)) = Self::get_from_cache(pool, &cache_key).await {
            let current_time = chrono::Utc::now().timestamp();
            let cache_age = current_time - cached_account.cached_at;

            if cache_age < config.kora.cache.account_ttl as i64 {
                return Ok(cached_account.account);
            }
        }

        let account = Self::get_account_from_rpc_and_cache(
            rpc_client,
            pubkey,
            pool,
            config.kora.cache.account_ttl,
        )
        .await?;

        Ok(account)
    }

    /// Get the latest blockhash, using Redis cache when available.
    ///
    /// Reduces RPC load by caching the blockhash with a short TTL (5s).
    /// If the cache is unavailable or errors occur, falls back to a direct RPC call.
    pub async fn get_or_fetch_latest_blockhash(
        config: &Config,
        rpc_client: &RpcClient,
    ) -> Result<Hash, KoraError> {
        let Some(pool) = Self::pool(config) else {
            return Self::fetch_blockhash_from_rpc(rpc_client).await;
        };

        match Self::get_blockhash_from_cache(pool).await {
            Ok(Some(hash)) => return Ok(hash),
            Ok(None) => {}
            Err(e) => {
                log::warn!("Failed to get blockhash from cache, falling back to RPC: {e}");
            }
        }

        let hash = Self::fetch_blockhash_from_rpc(rpc_client).await?;

        if let Err(e) = Self::set_blockhash_in_cache(pool, &hash).await {
            log::warn!("Failed to cache blockhash: {e}");
            // Don't fail the request if caching fails
        }

        Ok(hash)
    }

    async fn fetch_blockhash_from_rpc(rpc_client: &RpcClient) -> Result<Hash, KoraError> {
        let (blockhash, _) = rpc_client
            .get_latest_blockhash_with_commitment(CommitmentConfig::confirmed())
            .await
            .map_err(|e| KoraError::RpcError(sanitize_error!(e)))?;
        Ok(blockhash)
    }

    async fn get_blockhash_from_cache(pool: &Pool) -> Result<Option<Hash>, KoraError> {
        let mut conn = Self::get_connection(pool).await?;

        let cached: Option<String> =
            conn.get(Self::namespaced(BLOCKHASH_CACHE_KEY.to_string())).await.map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Failed to get blockhash from cache: {}",
                    sanitize_error!(e)
                ))
            })?;

        match cached {
            Some(s) => {
                let hash = Hash::from_str(&s).map_err(|e| {
                    KoraError::InternalServerError(format!("Failed to parse cached blockhash: {e}"))
                })?;
                Ok(Some(hash))
            }
            None => Ok(None),
        }
    }

    async fn set_blockhash_in_cache(pool: &Pool, hash: &Hash) -> Result<(), KoraError> {
        let mut conn = Self::get_connection(pool).await?;

        conn.set_ex::<_, _, ()>(
            Self::namespaced(BLOCKHASH_CACHE_KEY.to_string()),
            hash.to_string(),
            BLOCKHASH_TTL,
        )
        .await
        .map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to set blockhash in cache: {}",
                sanitize_error!(e)
            ))
        })?;

        Ok(())
    }

    /// Cache key for a token price. Includes the `PriceSource` so entries
    /// written by one oracle (e.g. Mock) are not served when the node is
    /// reconfigured to a different source (e.g. Jupiter) against the same
    /// Redis instance.
    fn get_price_key(mint_address: &str, source: &PriceSource) -> String {
        Self::namespaced(format!(
            "{PRICE_CACHE_KEY_PREFIX}:{}:{mint_address}",
            source.as_cache_key()
        ))
    }

    /// Return the process-wide `RetryingPriceOracle`, building it on first use.
    ///
    /// Initialization is fallible (Jupiter requires `JUPITER_API_KEY`); on
    /// failure the cell is left empty so a later call can retry.
    async fn get_price_oracle_singleton(
        config: &Config,
    ) -> Result<Arc<RetryingPriceOracle>, KoraError> {
        let requested = &config.validation.price_source;
        let (initialized, oracle) = PRICE_ORACLE
            .get_or_try_init(|| async {
                let source = config.validation.price_source.clone();
                let inner = get_price_oracle(
                    source.clone(),
                    config.validation.custom_price_source.as_ref(),
                )?;
                Ok::<_, KoraError>((
                    source,
                    Arc::new(RetryingPriceOracle::new(
                        PRICE_ORACLE_MAX_RETRIES,
                        PRICE_ORACLE_BASE_DELAY,
                        inner,
                    )),
                ))
            })
            .await?;
        if initialized != requested {
            log::warn!(
                "Price oracle already initialized with {:?}; ignoring request for {:?}. \
                 The price_source is fixed for the lifetime of the process.",
                initialized,
                requested
            );
        }
        Ok(oracle.clone())
    }

    /// Get (or insert) the lock that serializes oracle fetches for `mint`.
    async fn get_price_fetch_lock(mint: &str) -> Arc<Mutex<()>> {
        let map_cell = PRICE_FETCH_LOCKS.get_or_init(|| async { Mutex::new(HashMap::new()) }).await;
        let mut map = map_cell.lock().await;
        map.entry(mint.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    /// Read cached prices for the given mints from Redis. Mints with no entry
    /// (or whose entry fails to deserialize) are returned in `misses`.
    ///
    /// Any cached price that `freshness` marks stale is treated as a miss so
    /// the caller refetches a fresh price instead of letting downstream
    /// staleness validation reject the request.
    async fn get_prices_from_cache(
        pool: &Pool,
        source: &PriceSource,
        mint_addresses: &[String],
        freshness: PriceFreshness,
    ) -> Result<(HashMap<String, TokenPrice>, Vec<String>), KoraError> {
        let mut conn = Self::get_connection(pool).await?;

        let keys: Vec<String> =
            mint_addresses.iter().map(|m| Self::get_price_key(m, source)).collect();

        // MGET returns Vec<Option<String>> aligned with the input keys.
        let raw: Vec<Option<String>> = conn.mget(&keys).await.map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to get prices from cache: {}",
                sanitize_error!(e)
            ))
        })?;

        let mut hits = HashMap::new();
        let mut misses = Vec::new();

        for (mint, value) in mint_addresses.iter().zip(raw) {
            match value.as_deref().map(serde_json::from_str::<TokenPrice>) {
                Some(Ok(price)) => {
                    if Self::is_cached_price_stale(&price, freshness) {
                        misses.push(mint.clone());
                    } else {
                        hits.insert(mint.clone(), price);
                    }
                }
                Some(Err(e)) => {
                    log::warn!("Failed to deserialize cached price for {mint}: {e}");
                    misses.push(mint.clone());
                }
                None => misses.push(mint.clone()),
            }
        }

        Ok((hits, misses))
    }

    async fn set_prices_in_cache(
        pool: &Pool,
        source: &PriceSource,
        prices: &HashMap<String, TokenPrice>,
        ttl: u64,
    ) -> Result<(), KoraError> {
        if prices.is_empty() {
            return Ok(());
        }

        let mut conn = Self::get_connection(pool).await?;
        let mut pipe = redis::pipe();

        for (mint, price) in prices {
            let serialized = match serde_json::to_string(price) {
                Ok(s) => s,
                Err(e) => {
                    log::warn!("Failed to serialize price for {mint}: {}", sanitize_error!(e));
                    continue;
                }
            };
            let key = Self::get_price_key(mint, source);
            pipe.set_ex(&key, serialized, ttl);
        }

        if let Err(e) = pipe.query_async::<()>(&mut conn).await {
            log::warn!("Failed to cache prices in batch: {}", sanitize_error!(e));
        }

        Ok(())
    }

    /// Returns `true` if a cached price would fail downstream staleness
    /// validation and should be refetched: its `block_id` is at or below the
    /// minimum-fresh slot, or it fails the `max_price_age_secs` check. Cached
    /// prices missing a `block_id` are treated as fresh here; the validation
    /// layer enforces the missing-block_id case. Cached prices missing an
    /// update time are refetched while the age check is on.
    fn is_cached_price_stale(price: &TokenPrice, freshness: PriceFreshness) -> bool {
        let slot_stale = match (freshness.min_block_id, price.block_id) {
            (Some(threshold), Some(block_id)) => block_id <= threshold,
            _ => false,
        };
        slot_stale || price.check_age("", freshness.max_age_secs, freshness.now).is_err()
    }

    /// Compute what a cached price must satisfy to be considered fresh.
    /// `min_block_id` is `None` when slot staleness validation is disabled
    /// (`max_price_staleness_slots == 0`), so the cache layer doesn't pay for
    /// an extra `get_slot` RPC.
    async fn price_freshness(
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<PriceFreshness, KoraError> {
        let max_staleness = config.validation.max_price_staleness_slots;
        let min_block_id = if max_staleness == 0 {
            None
        } else {
            let current_slot = rpc_client.get_slot().await.map_err(|e| {
                KoraError::RpcError(format!("Failed to get current slot: {}", sanitize_error!(e)))
            })?;
            Some(current_slot.saturating_sub(max_staleness))
        };
        Ok(PriceFreshness {
            min_block_id,
            max_age_secs: config.validation.max_price_age_secs,
            now: chrono::Utc::now().timestamp(),
        })
    }

    /// Get token prices for the given mints, using Redis cache when available.
    ///
    /// On cache miss, fetches only the missing mints from the configured price
    /// oracle (Jupiter or Mock) and writes the results back with `price_ttl`.
    /// Falls back to a direct oracle call when caching is disabled or unreachable.
    /// Setting `price_ttl = 0` disables price caching independently of the
    /// global cache switch (so account caching can stay on).
    ///
    /// When `validation.max_price_staleness_slots > 0`, cached prices whose
    /// `block_id` is older than the threshold are treated as misses and
    /// refetched, and likewise for `max_price_age_secs` and `updated_at`, so a stale-but-cached price is replaced transparently
    /// instead of being served to the staleness validator only to be rejected.
    pub async fn get_or_fetch_token_prices(
        rpc_client: &RpcClient,
        config: &Config,
        mint_addresses: &[String],
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        if mint_addresses.is_empty() {
            return Ok(HashMap::new());
        }

        // If cache is disabled globally, pool not initialized, or price caching
        // is opted out via `price_ttl = 0`, go straight to the oracle.
        let Some(pool) = Self::pool(config).filter(|_| config.kora.cache.price_ttl != 0) else {
            return Self::get_price_oracle_singleton(config)
                .await?
                .get_token_prices(mint_addresses)
                .await;
        };

        let freshness = Self::price_freshness(rpc_client, config).await?;
        let source = &config.validation.price_source;

        // Try cache first; on errors, fall through to a full live fetch.
        let (mut hits, misses) =
            match Self::get_prices_from_cache(pool, source, mint_addresses, freshness).await {
                Ok(result) => result,
                Err(e) => {
                    log::warn!("Failed to read prices from cache, falling back to oracle: {e}");
                    return Self::get_price_oracle_singleton(config)
                        .await?
                        .get_token_prices(mint_addresses)
                        .await;
                }
            };

        if misses.is_empty() {
            return Ok(hits);
        }

        let fetched = Self::fetch_misses_with_singleflight(config, pool, misses, freshness).await?;
        hits.extend(fetched);
        Ok(hits)
    }

    /// Fetch the given mints from the oracle while coalescing concurrent
    /// requests for the same key.
    ///
    /// Per-mint locks are acquired in sorted order so concurrent batch
    /// requests with overlapping mint sets queue deterministically rather
    /// than deadlocking. After the locks are held, the cache is re-read so
    /// requests that lost the race read whatever the leader just wrote.
    async fn fetch_misses_with_singleflight(
        config: &Config,
        pool: &Pool,
        misses: Vec<String>,
        freshness: PriceFreshness,
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        let mut sorted_misses = misses;
        sorted_misses.sort();
        sorted_misses.dedup();

        let mut guards = Vec::with_capacity(sorted_misses.len());
        for mint in &sorted_misses {
            let lock = Self::get_price_fetch_lock(mint).await;
            guards.push(lock.lock_owned().await);
        }

        let source = &config.validation.price_source;

        // Re-read the cache while holding the locks: prior leaders may have
        // populated some keys while we waited.
        let (mut hits, still_missing) =
            match Self::get_prices_from_cache(pool, source, &sorted_misses, freshness).await {
                Ok(result) => result,
                Err(e) => {
                    log::warn!("Failed to re-read prices from cache after lock acquisition: {e}");
                    (HashMap::new(), sorted_misses)
                }
            };

        if !still_missing.is_empty() {
            let oracle = Self::get_price_oracle_singleton(config).await?;
            let fetched = oracle.get_token_prices(&still_missing).await?;
            if let Err(e) =
                Self::set_prices_in_cache(pool, source, &fetched, config.kora.cache.price_ttl).await
            {
                log::warn!("Failed to cache fetched prices: {e}");
            }
            hits.extend(fetched);
        }

        drop(guards);
        Ok(hits)
    }

    /// Get a single token price, using Redis cache when available.
    pub async fn get_or_fetch_token_price(
        rpc_client: &RpcClient,
        config: &Config,
        mint_address: &str,
    ) -> Result<TokenPrice, KoraError> {
        let prices =
            Self::get_or_fetch_token_prices(rpc_client, config, &[mint_address.to_string()])
                .await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::InternalServerError(format!(
                "Failed to fetch token price for {mint_address}"
            ))
        })
    }

    /// Always read current account state. A missing account is distinct from a failed
    /// request, since payment accounts may be created by the transaction itself.
    pub(crate) async fn refresh_multiple_accounts(
        config: &Config,
        rpc_client: &RpcClient,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<Option<Account>>, KoraError> {
        let mut results = Vec::with_capacity(pubkeys.len());
        for batch in pubkeys.chunks(MAX_MULTIPLE_ACCOUNTS) {
            let accounts = rpc_client.get_multiple_accounts(batch).await?;
            if accounts.len() != batch.len() {
                return Err(KoraError::RpcError(format!(
                    "getMultipleAccounts returned {} accounts for {} keys",
                    accounts.len(),
                    batch.len()
                )));
            }
            if let Some(pool) = Self::pool(config) {
                Self::cache_accounts(pool, batch, &accounts, config.kora.cache.account_ttl).await;
            }
            results.extend(accounts);
        }
        Ok(results)
    }

    async fn cache_accounts(
        pool: &Pool,
        pubkeys: &[Pubkey],
        accounts: &[Option<Account>],
        ttl: u64,
    ) {
        let mut pipe = redis::pipe();
        let cached_at = chrono::Utc::now().timestamp();
        for (key, account) in pubkeys.iter().zip(accounts) {
            let Some(account) = account else { continue };
            let cached = CachedAccount { account: account.clone(), cached_at };
            match serde_json::to_string(&cached) {
                Ok(data) => {
                    pipe.set_ex(Self::get_account_key(key), data, ttl);
                }
                Err(e) => {
                    log::warn!("Failed to serialize cache data for {key}: {}", sanitize_error!(e))
                }
            }
        }
        if pipe.is_empty() {
            return;
        }
        match Self::get_connection(pool).await {
            Ok(mut conn) => {
                if let Err(e) = pipe.query_async::<()>(&mut conn).await {
                    log::warn!("Failed to cache accounts in batch: {}", sanitize_error!(e));
                }
            }
            Err(e) => log::warn!("Failed to get cache connection: {}", sanitize_error!(e)),
        }
    }

    /// Get multiple accounts, using Redis cache when available.
    pub async fn get_multiple_accounts(
        config: &Config,
        rpc_client: &RpcClient,
        pubkeys: &[Pubkey],
    ) -> Result<Vec<Account>, KoraError> {
        if pubkeys.is_empty() {
            return Ok(vec![]);
        }

        let mut results = vec![None; pubkeys.len()];
        if let Some(pool) = Self::pool(config) {
            Self::read_cached_accounts(pool, pubkeys, &mut results, config.kora.cache.account_ttl)
                .await;
        }

        let missing: Vec<_> = pubkeys
            .iter()
            .zip(&results)
            .filter_map(|(key, account)| account.is_none().then_some(*key))
            .collect();
        let fetched = Self::refresh_multiple_accounts(config, rpc_client, &missing).await?;
        for (slot, account) in results.iter_mut().filter(|slot| slot.is_none()).zip(fetched) {
            *slot = account;
        }
        results
            .into_iter()
            .zip(pubkeys)
            .map(|(account, key)| {
                account.ok_or_else(|| KoraError::AccountNotFound(key.to_string()))
            })
            .collect()
    }

    async fn read_cached_accounts(
        pool: &Pool,
        pubkeys: &[Pubkey],
        results: &mut [Option<Account>],
        ttl: u64,
    ) {
        let mut conn = match Self::get_connection(pool).await {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                    "Failed to get cache connection, falling back to RPC: {}",
                    sanitize_error!(e)
                );
                return;
            }
        };

        let keys: Vec<String> = pubkeys.iter().map(Self::get_account_key).collect();
        let raw: Vec<Option<String>> = match conn.mget(&keys).await {
            Ok(r) => r,
            Err(e) => {
                log::warn!("Failed to get multiple accounts from cache: {}", sanitize_error!(e));
                return;
            }
        };

        let now = chrono::Utc::now().timestamp();
        for ((key, slot), value) in pubkeys.iter().zip(results).zip(raw) {
            let Some(data) = value else { continue };
            match serde_json::from_str::<CachedAccount>(&data) {
                Ok(cached) if now - cached.cached_at < ttl as i64 => *slot = Some(cached.account),
                Ok(_) => {}
                Err(e) => log::warn!(
                    "Failed to deserialize cached account for {key}: {}",
                    sanitize_error!(e)
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{
        common::{create_mock_token_account, RpcMockBuilder},
        config_mock::ConfigMockBuilder,
    };
    use chrono::Utc;
    use redis::cmd;
    use serde_json::json;
    use solana_client::rpc_request::RpcRequest;
    use std::env;

    #[cfg(not(feature = "unsafe-debug"))]
    #[tokio::test]
    async fn test_fetch_blockhash_from_rpc_redacts_provider_url_credentials() {
        let rpc_client =
            RpcClient::new("http://127.0.0.1:1/PATHSECRET?api-key=QUERYSECRET".to_string());

        let err = CacheUtil::fetch_blockhash_from_rpc(&rpc_client).await.unwrap_err().to_string();

        assert!(err.contains("127.0.0.1:1"), "transport error should name the host: {err}");
        assert!(!err.contains("PATHSECRET"));
        assert!(!err.contains("QUERYSECRET"));
    }

    #[tokio::test]
    async fn test_is_cache_enabled_disabled() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();

        let config = get_config().unwrap();
        assert!(!CacheUtil::is_cache_enabled(&config));
    }

    #[tokio::test]
    async fn test_is_cache_enabled_no_url() {
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(true)
            .with_cache_url(None)
            .build_and_setup();

        let config = get_config().unwrap();
        assert!(!CacheUtil::is_cache_enabled(&config));
    }

    #[tokio::test]
    async fn test_is_cache_enabled_with_url() {
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(true)
            .with_cache_url(Some("redis://localhost:6379".to_string()))
            .build_and_setup();

        let config = get_config().unwrap();
        assert!(CacheUtil::is_cache_enabled(&config));
    }

    #[tokio::test]
    async fn test_get_account_key_format() {
        let pubkey = Pubkey::new_unique();
        let key = CacheUtil::get_account_key(&pubkey);
        assert_eq!(key, format!("account:{pubkey}"));
    }

    #[test]
    fn test_cluster_key_separates_clusters() {
        let key = format!("{ACCOUNT_CACHE_KEY}:{}", Pubkey::new_unique());
        let mainnet = CacheUtil::cluster_key(Some("mainnet-genesis"), key.clone());
        let devnet = CacheUtil::cluster_key(Some("devnet-genesis"), key.clone());
        assert_ne!(mainnet, devnet);
        assert_eq!(mainnet, format!("mainnet-genesis:{key}"));
        assert_eq!(CacheUtil::cluster_key(None, key.clone()), key);
    }

    #[tokio::test]
    async fn test_get_price_key_format() {
        let mint = Pubkey::new_unique().to_string();
        let jupiter_key = CacheUtil::get_price_key(&mint, &PriceSource::Jupiter);
        let mock_key = CacheUtil::get_price_key(&mint, &PriceSource::Mock);
        assert_eq!(jupiter_key, format!("kora:price:jupiter:{mint}"));
        assert_eq!(mock_key, format!("kora:price:mock:{mint}"));
        assert_ne!(jupiter_key, mock_key);
    }

    #[test]
    fn test_cached_price_past_max_age_is_stale() {
        let now = 1_800_000_000;
        let freshness = PriceFreshness { min_block_id: None, max_age_secs: 60, now };
        let cached = |updated_at| TokenPrice {
            price: rust_decimal::Decimal::ONE,
            confidence: 0.95,
            source: PriceSource::CoinGecko,
            block_id: None,
            updated_at,
        };

        assert!(!CacheUtil::is_cached_price_stale(&cached(Some(now - 60)), freshness));
        assert!(CacheUtil::is_cached_price_stale(&cached(Some(now - 61)), freshness));
        assert!(CacheUtil::is_cached_price_stale(&cached(None), freshness));
        assert!(!CacheUtil::is_cached_price_stale(
            &cached(None),
            PriceFreshness { max_age_secs: 0, ..freshness }
        ));
    }

    #[tokio::test]
    async fn test_get_or_fetch_token_prices_empty_returns_empty() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let config = get_config().unwrap();
        let rpc_client = RpcMockBuilder::new().build();

        let prices = CacheUtil::get_or_fetch_token_prices(&rpc_client, &config, &[]).await.unwrap();
        assert!(prices.is_empty());
    }

    #[tokio::test]
    async fn test_get_or_fetch_token_prices_cache_disabled_falls_back_to_oracle() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let config = get_config().unwrap();
        let rpc_client = RpcMockBuilder::new().build();

        let mint = Pubkey::new_unique().to_string();
        let prices =
            CacheUtil::get_or_fetch_token_prices(&rpc_client, &config, std::slice::from_ref(&mint))
                .await
                .unwrap();

        // Mock oracle (default in ConfigMockBuilder) always returns a price for any mint.
        assert!(prices.contains_key(&mint));
    }

    #[tokio::test]
    async fn test_get_or_fetch_token_prices_zero_ttl_bypasses_cache() {
        // Cache enabled globally (so account caching would still run), but
        // price_ttl = 0 should opt price lookups out of Redis entirely.
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(true)
            .with_cache_url(Some("redis://localhost:6379".to_string()))
            .build_and_setup();

        let mut config = get_config().unwrap();
        config.kora.cache.price_ttl = 0;
        let rpc_client = RpcMockBuilder::new().build();

        let mint = Pubkey::new_unique().to_string();
        // No real Redis is needed: the zero-ttl branch must short-circuit before any pool access.
        let prices =
            CacheUtil::get_or_fetch_token_prices(&rpc_client, &config, std::slice::from_ref(&mint))
                .await
                .unwrap();

        assert!(prices.contains_key(&mint));
    }

    #[tokio::test]
    async fn test_get_account_from_rpc_success() {
        let pubkey = Pubkey::new_unique();
        let expected_account = create_mock_token_account(&pubkey, &Pubkey::new_unique());

        let rpc_client = RpcMockBuilder::new().with_account_info(&expected_account).build();

        let result = CacheUtil::get_account_from_rpc(&rpc_client, &pubkey).await;

        assert!(result.is_ok());
        let account = result.unwrap();
        assert_eq!(account.lamports, expected_account.lamports);
        assert_eq!(account.owner, expected_account.owner);
    }

    #[tokio::test]
    async fn test_get_account_from_rpc_error() {
        let pubkey = Pubkey::new_unique();
        let rpc_client = RpcMockBuilder::new().with_account_not_found().build();

        let result = CacheUtil::get_account_from_rpc(&rpc_client, &pubkey).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            KoraError::AccountNotFound(account_key) => {
                assert_eq!(account_key, pubkey.to_string());
            }
            _ => panic!("Expected AccountNotFound for account not found error"),
        }
    }

    #[tokio::test]
    async fn test_get_account_cache_disabled_fallback_to_rpc() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();

        let pubkey = Pubkey::new_unique();
        let expected_account = create_mock_token_account(&pubkey, &Pubkey::new_unique());

        let rpc_client = RpcMockBuilder::new().with_account_info(&expected_account).build();

        let config = get_config().unwrap();
        let result = CacheUtil::get_account(&config, &rpc_client, &pubkey, false).await;

        assert!(result.is_ok());
        let account = result.unwrap();
        assert_eq!(account.lamports, expected_account.lamports);
    }

    #[tokio::test]
    async fn test_get_account_force_refresh_bypasses_cache() {
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(false) // Force RPC fallback for simplicity
            .build_and_setup();
        let config = get_config().unwrap();

        let pubkey = Pubkey::new_unique();
        let expected_account = create_mock_token_account(&pubkey, &Pubkey::new_unique());

        let rpc_client = RpcMockBuilder::new().with_account_info(&expected_account).build();

        let result = CacheUtil::get_account(&config, &rpc_client, &pubkey, true).await;

        assert!(result.is_ok());
        let account = result.unwrap();
        assert_eq!(account.lamports, expected_account.lamports);
    }

    #[tokio::test]
    async fn test_get_multiple_accounts_cache_disabled() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let config = get_config().unwrap();

        let pubkey1 = Pubkey::new_unique();
        let pubkey2 = Pubkey::new_unique();
        let pubkeys = vec![pubkey1, pubkey2];

        let acc1 = create_mock_token_account(&pubkey1, &Pubkey::new_unique());
        let acc2 = create_mock_token_account(&pubkey2, &Pubkey::new_unique());

        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(acc1.clone()), Some(acc2.clone())])
            .build();

        let result =
            CacheUtil::get_multiple_accounts(&config, &rpc_client, &pubkeys).await.unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].lamports, acc1.lamports);
        assert_eq!(result[1].lamports, acc2.lamports);
    }

    #[tokio::test]
    async fn test_refresh_multiple_accounts_preserves_missing_entries_across_batches() {
        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let keys: Vec<_> = (0..=MAX_MULTIPLE_ACCOUNTS).map(|_| Pubkey::new_unique()).collect();
        let last = create_mock_token_account(&keys[MAX_MULTIPLE_ACCOUNTS], &Pubkey::new_unique());
        let client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![None; MAX_MULTIPLE_ACCOUNTS])
            .with_multiple_accounts_info(vec![Some(last.clone())])
            .build();

        let accounts = CacheUtil::refresh_multiple_accounts(&config, &client, &keys).await.unwrap();
        assert_eq!(accounts.len(), keys.len());
        assert!(accounts[..MAX_MULTIPLE_ACCOUNTS].iter().all(Option::is_none));
        assert_eq!(accounts[MAX_MULTIPLE_ACCOUNTS], Some(last));
    }

    #[tokio::test]
    async fn test_refresh_multiple_accounts_rejects_wrong_response_length() {
        let config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        let keys = [Pubkey::new_unique(), Pubkey::new_unique()];
        for count in [1, 3] {
            let client =
                RpcMockBuilder::new().with_multiple_accounts_info(vec![None; count]).build();
            let result = CacheUtil::refresh_multiple_accounts(&config, &client, &keys).await;
            assert!(matches!(result, Err(KoraError::RpcError(_))));
        }
    }

    #[tokio::test]
    async fn test_get_multiple_accounts_rpc_returns_none() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let config = get_config().unwrap();

        let pubkey1 = Pubkey::new_unique();
        let pubkeys = vec![pubkey1];

        let rpc_client = RpcMockBuilder::new().with_multiple_accounts_info(vec![None]).build();

        let result = CacheUtil::get_multiple_accounts(&config, &rpc_client, &pubkeys).await;

        assert!(result.is_err());
        match result.unwrap_err() {
            KoraError::AccountNotFound(pk) => assert_eq!(pk, pubkey1.to_string()),
            _ => panic!("Expected AccountNotFound error"),
        }
    }

    #[tokio::test]
    async fn test_get_or_fetch_blockhash_cache_disabled() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();

        let rpc_client = RpcMockBuilder::new().with_blockhash().build();

        let config = get_config().unwrap();
        let result = CacheUtil::get_or_fetch_latest_blockhash(&config, &rpc_client).await;

        assert!(result.is_ok(), "Should successfully get blockhash with cache disabled");
        let hash = result.unwrap();
        assert_ne!(hash, Hash::default(), "Blockhash should not be the default hash");
    }

    #[tokio::test]
    async fn test_fetch_blockhash_from_rpc_success() {
        let rpc_client = RpcMockBuilder::new().with_blockhash().build();

        let result = CacheUtil::fetch_blockhash_from_rpc(&rpc_client).await;

        assert!(result.is_ok(), "Should successfully fetch blockhash from RPC");
        let hash = result.unwrap();
        assert_ne!(hash, Hash::default(), "Blockhash should not be the default hash");
    }

    // Run with: KORA_REDIS_URL="redis://127.0.0.1:6379" cargo test -p kora-lib test_redis -- --include-ignored
    #[tokio::test]
    #[ignore]
    async fn test_redis_get_multiple_accounts_all_cache_hits() {
        let redis_url = env::var("KORA_REDIS_URL")
            .expect("KORA_REDIS_URL must be set to run Redis integration tests");
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(true)
            .with_cache_url(Some(redis_url))
            .build_and_setup();

        let rpc_client = RpcMockBuilder::new()
            .with_custom_mock(RpcRequest::GetGenesisHash, json!(Hash::new_unique().to_string()))
            .build();
        let _ = CacheUtil::init(&rpc_client).await;
        let config = get_config().unwrap();

        let pool = CACHE_POOL.get().unwrap().as_ref().unwrap();
        let pubkey1 = Pubkey::new_unique();
        let pubkey2 = Pubkey::new_unique();

        let acc1 = crate::tests::account_mock::create_mock_token2022_mint_account(6);
        let acc2 = create_mock_token_account(&pubkey2, &Pubkey::new_unique());

        let cached1 = CachedAccount { account: acc1.clone(), cached_at: Utc::now().timestamp() };
        let cached2 = CachedAccount { account: acc2.clone(), cached_at: Utc::now().timestamp() };

        CacheUtil::set_in_cache(pool, &CacheUtil::get_account_key(&pubkey1), &cached1, 60)
            .await
            .unwrap();
        CacheUtil::set_in_cache(pool, &CacheUtil::get_account_key(&pubkey2), &cached2, 60)
            .await
            .unwrap();

        // NO GetMultipleAccounts mock registered, so if it hits RPC it will panic/fail
        let rpc_client = RpcMockBuilder::new().build();

        let result = CacheUtil::get_multiple_accounts(&config, &rpc_client, &[pubkey1, pubkey2])
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].lamports, acc1.lamports);
        assert_eq!(result[1].lamports, acc2.lamports);

        // Both standalone get_mint (force_refresh = false) and request
        // pricing can use Redis. Neither can satisfy a later fresh check.
        let mint =
            crate::token::token::TokenUtil::get_mint(&config, &rpc_client, &pubkey1).await.unwrap();
        assert_eq!(mint.decimals(), 6);
        let request = RequestAccounts::default();
        let priced = request.fetch_allow_cached(&config, &rpc_client, &[pubkey1]).await.unwrap();
        assert_eq!(priced.require(&pubkey1).unwrap(), &acc1);
        let changed = crate::tests::account_mock::create_mock_token2022_mint_account(9);
        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(changed.clone()), None])
            .build();
        let fresh = request.fetch(&config, &rpc_client, &[pubkey1, pubkey2]).await.unwrap();
        assert_eq!(fresh.require(&pubkey1).unwrap(), &changed);
        assert_eq!(fresh.get(&pubkey2).unwrap(), None);
        let cached =
            CacheUtil::get_multiple_accounts(&config, &rpc_client, &[pubkey1]).await.unwrap();
        assert_eq!(cached, vec![changed]);

        let mut conn = CacheUtil::get_connection(pool).await.unwrap();
        let _: () = cmd("DEL")
            .arg(CacheUtil::get_account_key(&pubkey1))
            .query_async(&mut conn)
            .await
            .unwrap();
        let _: () = cmd("DEL")
            .arg(CacheUtil::get_account_key(&pubkey2))
            .query_async(&mut conn)
            .await
            .unwrap();
    }

    // Run with: KORA_REDIS_URL="redis://127.0.0.1:6379" cargo test -p kora-lib test_redis -- --include-ignored
    #[tokio::test]
    #[ignore]
    async fn test_redis_get_multiple_accounts_partial_cache_miss() {
        let redis_url = env::var("KORA_REDIS_URL")
            .expect("KORA_REDIS_URL must be set to run Redis integration tests");
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(true)
            .with_cache_url(Some(redis_url))
            .build_and_setup();

        let rpc_client = RpcMockBuilder::new()
            .with_custom_mock(RpcRequest::GetGenesisHash, json!(Hash::new_unique().to_string()))
            .build();
        let _ = CacheUtil::init(&rpc_client).await;
        let config = get_config().unwrap();

        let pool = CACHE_POOL.get().unwrap().as_ref().unwrap();
        let pubkey1 = Pubkey::new_unique(); // cached
        let pubkey2 = Pubkey::new_unique(); // miss

        let acc1 = create_mock_token_account(&pubkey1, &Pubkey::new_unique());
        let acc2 = create_mock_token_account(&pubkey2, &Pubkey::new_unique());

        let cached1 = CachedAccount { account: acc1.clone(), cached_at: Utc::now().timestamp() };

        CacheUtil::set_in_cache(pool, &CacheUtil::get_account_key(&pubkey1), &cached1, 60)
            .await
            .unwrap();

        let mut conn = CacheUtil::get_connection(pool).await.unwrap();
        let _: () = cmd("DEL")
            .arg(CacheUtil::get_account_key(&pubkey2))
            .query_async(&mut conn)
            .await
            .unwrap();

        let rpc_client =
            RpcMockBuilder::new().with_multiple_accounts_info(vec![Some(acc2.clone())]).build();

        let result = CacheUtil::get_multiple_accounts(&config, &rpc_client, &[pubkey1, pubkey2])
            .await
            .unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].lamports, acc1.lamports);
        assert_eq!(result[1].lamports, acc2.lamports);

        let mut conn = CacheUtil::get_connection(pool).await.unwrap();
        let _: () = cmd("DEL")
            .arg(CacheUtil::get_account_key(&pubkey1))
            .query_async(&mut conn)
            .await
            .unwrap();
        let _: () = cmd("DEL")
            .arg(CacheUtil::get_account_key(&pubkey2))
            .query_async(&mut conn)
            .await
            .unwrap();
    }
}
