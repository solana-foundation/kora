use crate::{
    config::CustomPriceSourceConfig,
    error::KoraError,
    oracle::{
        coingecko::CoinGeckoPriceOracle, custom::CustomPriceOracle, jupiter::JupiterPriceOracle,
        utils::OracleUtil,
    },
    validator::math_validator,
};
#[cfg(test)]
use mockall::automock;
use reqwest::Client;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::time::sleep;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenPrice {
    pub price: Decimal,
    pub confidence: f64,
    pub source: PriceSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_id: Option<u64>,
    /// Unix seconds of the source's last update of this price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

const MAX_FUTURE_SKEW_SECS: i64 = 60;

impl TokenPrice {
    pub fn check_age(&self, label: &str, max_age_secs: u64, now: i64) -> Result<(), KoraError> {
        if max_age_secs == 0 {
            return Ok(());
        }
        let updated_at = self.updated_at.ok_or_else(|| {
            KoraError::ValidationError(format!(
                "Oracle price data{label} has no update time; cannot verify age"
            ))
        })?;
        if updated_at > now.saturating_add(MAX_FUTURE_SKEW_SECS) {
            return Err(KoraError::ValidationError(format!(
                "Oracle price data{label} has future update time: {updated_at} exceeds now ({now}) by more than {MAX_FUTURE_SKEW_SECS}s"
            )));
        }
        let age = u64::try_from(now.saturating_sub(updated_at)).unwrap_or(0);
        if age > max_age_secs {
            return Err(KoraError::ValidationError(format!(
                "Oracle price data{label} is stale: age {age}s exceeds max {max_age_secs}s"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum PriceSource {
    Jupiter,
    CoinGecko,
    Custom,
    Mock,
}

impl PriceSource {
    /// Stable lowercase identifier used in cache keys; changing these values
    /// invalidates existing Redis entries.
    pub fn as_cache_key(&self) -> &'static str {
        match self {
            PriceSource::Jupiter => "jupiter",
            PriceSource::CoinGecko => "coingecko",
            PriceSource::Custom => "custom",
            PriceSource::Mock => "mock",
        }
    }
}

#[cfg_attr(test, automock)]
#[async_trait::async_trait]
pub trait PriceOracle {
    async fn get_price(&self, client: &Client, mint_address: &str)
        -> Result<TokenPrice, KoraError>;

    async fn get_prices(
        &self,
        client: &Client,
        mint_addresses: &[String],
    ) -> Result<HashMap<String, TokenPrice>, KoraError>;
}

pub struct RetryingPriceOracle {
    client: Client,
    max_retries: u32,
    base_delay: Duration,
    oracle: Arc<dyn PriceOracle + Send + Sync>,
}

const MAX_REASONABLE_PRICE: f64 = 1_000_000.0;
const MIN_REASONABLE_PRICE: f64 = 0.000_000_001;

pub(crate) fn validate_usd_price(price: f64, mint: &str) -> Result<(), KoraError> {
    math_validator::validate_division(price)?;

    if price > MAX_REASONABLE_PRICE {
        log::error!(
            "Price data for mint {} exceeds reasonable bounds: {} > {}",
            mint,
            price,
            MAX_REASONABLE_PRICE
        );
        return Err(KoraError::RpcError(format!(
            "Price data for mint {} exceeds reasonable bounds",
            mint
        )));
    }

    if price < MIN_REASONABLE_PRICE {
        log::error!(
            "Price data for mint {} below reasonable bounds: {} < {}",
            mint,
            price,
            MIN_REASONABLE_PRICE
        );
        return Err(KoraError::RpcError(format!(
            "Price data for mint {} below reasonable bounds",
            mint
        )));
    }

    Ok(())
}

const ORACLE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ORACLE_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn get_price_oracle(
    source: PriceSource,
    custom: Option<&CustomPriceSourceConfig>,
) -> Result<Arc<dyn PriceOracle + Send + Sync>, KoraError> {
    match source {
        PriceSource::Jupiter => Ok(Arc::new(JupiterPriceOracle::new()?)),
        PriceSource::CoinGecko => Ok(Arc::new(CoinGeckoPriceOracle::new()?)),
        PriceSource::Custom => {
            let config = custom.ok_or_else(|| {
                KoraError::ConfigError(
                    "price_source = Custom requires [validation.custom_price_source]".to_string(),
                )
            })?;
            Ok(Arc::new(CustomPriceOracle::new(config)?))
        }
        PriceSource::Mock => Ok(OracleUtil::get_mock_oracle_price()),
    }
}

impl RetryingPriceOracle {
    pub fn new(
        max_retries: u32,
        base_delay: Duration,
        oracle: Arc<dyn PriceOracle + Send + Sync>,
    ) -> Self {
        let client = Client::builder()
            .connect_timeout(ORACLE_CONNECT_TIMEOUT)
            .timeout(ORACLE_REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("kora/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("Failed to build reqwest client");
        Self { client, max_retries, base_delay, oracle }
    }

    pub async fn get_token_price(&self, mint_address: &str) -> Result<TokenPrice, KoraError> {
        let prices = self.get_token_prices(&[mint_address.to_string()]).await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::InternalServerError("Failed to fetch token price".to_string())
        })
    }

    pub async fn get_token_prices(
        &self,
        mint_addresses: &[String],
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        if mint_addresses.is_empty() {
            return Ok(HashMap::new());
        }

        let mut last_error = None;
        let mut delay = self.base_delay;

        for attempt in 0..self.max_retries {
            let price_result = self.oracle.get_prices(&self.client, mint_addresses).await;

            match price_result {
                Ok(prices) => return Ok(prices),
                Err(e) => {
                    last_error = Some(e);
                    if attempt < self.max_retries - 1 {
                        sleep(delay).await;
                        delay *= 2; // Exponential backoff
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            KoraError::InternalServerError("Failed to fetch token prices".to_string())
        }))
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::tests::oracle_mock::{spawn_hanging_server, HangingOracle};
    use std::time::Duration;

    const NOW: i64 = 1_800_000_000;

    fn price_updated_at(updated_at: Option<i64>) -> TokenPrice {
        TokenPrice {
            price: Decimal::ONE,
            confidence: 0.95,
            source: PriceSource::CoinGecko,
            block_id: None,
            updated_at,
        }
    }

    #[test]
    fn test_check_age_accepts_prices_within_max_age() {
        for updated_at in [NOW, NOW - 60, NOW + 30, NOW + MAX_FUTURE_SKEW_SECS] {
            assert_eq!(price_updated_at(Some(updated_at)).check_age("", 60, NOW), Ok(()));
        }
    }

    #[test]
    fn test_check_age_rejects_far_future_timestamps() {
        for updated_at in [NOW + MAX_FUTURE_SKEW_SECS + 1, NOW * 1000] {
            assert_eq!(
                price_updated_at(Some(updated_at)).check_age(" for mint", 60, NOW),
                Err(KoraError::ValidationError(format!(
                    "Oracle price data for mint has future update time: {updated_at} exceeds now ({NOW}) by more than {MAX_FUTURE_SKEW_SECS}s"
                )))
            );
        }
    }

    #[test]
    fn test_check_age_rejects_old_or_undated_prices() {
        assert_eq!(
            price_updated_at(Some(NOW - 61)).check_age(" for mint", 60, NOW),
            Err(KoraError::ValidationError(
                "Oracle price data for mint is stale: age 61s exceeds max 60s".to_string()
            ))
        );
        assert_eq!(
            price_updated_at(None).check_age("", 60, NOW),
            Err(KoraError::ValidationError(
                "Oracle price data has no update time; cannot verify age".to_string()
            ))
        );
    }

    #[test]
    fn test_check_age_disabled_accepts_every_price() {
        for updated_at in [None, Some(0), Some(NOW - 1_000_000)] {
            assert_eq!(price_updated_at(updated_at).check_age("", 0, NOW), Ok(()));
        }
    }

    #[test]
    fn test_token_price_without_updated_at_deserializes() {
        let price: TokenPrice = serde_json::from_str(
            r#"{"price":"0.5","confidence":0.95,"source":"Jupiter","block_id":7}"#,
        )
        .unwrap();

        assert_eq!(price.updated_at, None);
        assert_eq!(price.block_id, Some(7));
        assert!(!serde_json::to_string(&price).unwrap().contains("updated_at"));
    }

    #[tokio::test]
    async fn test_price_oracle_retries() {
        let mut mock_oracle = MockPriceOracle::new();
        mock_oracle.expect_get_prices().times(1).returning(|_, mint_addresses| {
            let mut result = HashMap::new();
            for mint in mint_addresses {
                result.insert(
                    mint.clone(),
                    TokenPrice {
                        price: Decimal::from(1),
                        confidence: 0.95,
                        source: PriceSource::Jupiter,
                        block_id: None,
                        updated_at: None,
                    },
                );
            }
            Ok(result)
        });

        let oracle = RetryingPriceOracle::new(3, Duration::from_millis(100), Arc::new(mock_oracle));
        let result = oracle.get_token_price("test").await;
        assert!(result.is_ok());
    }
    #[tokio::test]
    async fn test_price_oracle_empty_mints() {
        let mut mock_oracle = MockPriceOracle::new();
        mock_oracle.expect_get_prices().times(0);

        let oracle = RetryingPriceOracle::new(3, Duration::from_millis(10), Arc::new(mock_oracle));
        let result = oracle.get_token_prices(&[]).await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }
    #[tokio::test]
    async fn test_price_oracle_retries_all_fail() {
        let mut mock_oracle = MockPriceOracle::new();
        mock_oracle
            .expect_get_prices()
            .times(3)
            .returning(|_, _| Err(KoraError::RpcError("mock error".to_string())));

        let oracle = RetryingPriceOracle::new(3, Duration::from_millis(10), Arc::new(mock_oracle));
        let result = oracle.get_token_prices(&["test_mint".to_string()]).await;
        assert!(result.is_err());
        assert_eq!(result.err(), Some(KoraError::RpcError("mock error".to_string())));
    }
    #[tokio::test]
    async fn test_price_oracle_retry_then_succeed() {
        let mut mock_oracle = MockPriceOracle::new();
        let mut call_count = 0u32;
        mock_oracle.expect_get_prices().times(2).returning(move |_, mint_addresses| {
            call_count += 1;
            if call_count == 1 {
                return Err(KoraError::RpcError("temporary error".to_string()));
            }
            let mut result = HashMap::new();
            for mint in mint_addresses {
                result.insert(
                    mint.clone(),
                    TokenPrice {
                        price: Decimal::from(42),
                        confidence: 0.95,
                        source: PriceSource::Jupiter,
                        block_id: None,
                        updated_at: None,
                    },
                );
            }
            Ok(result)
        });

        let oracle = RetryingPriceOracle::new(3, Duration::from_millis(10), Arc::new(mock_oracle));
        let result = oracle.get_token_price("test_mint").await;
        assert!(result.is_ok());
        let price = result.unwrap();
        assert_eq!(price.price, Decimal::from(42));
    }
    #[tokio::test]
    async fn test_get_token_price_not_found() {
        let mut mock_oracle = MockPriceOracle::new();
        mock_oracle.expect_get_prices().times(1).returning(|_, _| Ok(HashMap::new()));

        let oracle = RetryingPriceOracle::new(3, Duration::from_millis(10), Arc::new(mock_oracle));
        let result = oracle.get_token_price("missing_mint").await;
        assert!(result.is_err());
        assert!(matches!(result.err(), Some(KoraError::InternalServerError(_))));
    }

    #[tokio::test]
    async fn test_retrying_price_oracle_times_out_on_hanging_request() {
        let server_url = spawn_hanging_server();

        let hanging_oracle = Arc::new(HangingOracle { url: server_url });
        let retrying_oracle =
            RetryingPriceOracle::new(1, Duration::from_millis(10), hanging_oracle);

        let result = tokio::time::timeout(
            Duration::from_secs(15),
            retrying_oracle.get_token_prices(&["dummy_mint".to_string()]),
        )
        .await;

        assert!(result.is_ok(), "Expected request to actually timeout within the window");
        let inner_result = result.unwrap();
        assert!(inner_result.is_err());
    }
}
