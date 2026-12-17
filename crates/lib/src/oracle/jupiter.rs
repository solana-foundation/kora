use super::{
    common::{fetch_json, mints_with_sol_first, to_sol_prices, FetchError, UsdQuote},
    PriceOracle, PriceSource, TokenPrice,
};
use crate::{constant::JUPITER_API_URL, error::KoraError, sanitize_error};
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use reqwest::Client;
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

const JUPITER_AUTH_HEADER: &str = "x-api-key";

static GLOBAL_JUPITER_API_KEY: Lazy<Arc<RwLock<Option<String>>>> =
    Lazy::new(|| Arc::new(RwLock::new(None)));

/// Get the global Jupiter API key, falling back to environment variable
fn get_jupiter_api_key() -> Option<String> {
    let api_key_guard = GLOBAL_JUPITER_API_KEY.read();
    api_key_guard.clone().or_else(|| std::env::var("JUPITER_API_KEY").ok())
}

type JupiterResponse = HashMap<String, JupiterPriceData>;

#[derive(Debug, Deserialize)]
struct JupiterPriceData {
    #[serde(rename = "usdPrice")]
    usd_price: f64,
    #[serde(rename = "blockId")]
    block_id: u64,
    #[allow(dead_code)]
    decimals: u8,
    #[serde(rename = "priceChange24h")]
    #[allow(dead_code)]
    price_change_24h: Option<f64>,
}

fn jupiter_error(error: FetchError) -> KoraError {
    match error {
        FetchError::Request(e) => {
            KoraError::RpcError(format!("Jupiter API request failed: {}", sanitize_error!(e)))
        }
        FetchError::RateLimited => KoraError::RateLimitExceeded,
        FetchError::Status { status, .. } => {
            KoraError::RpcError(format!("Jupiter API error: {status}"))
        }
        FetchError::BodyTooLarge => {
            KoraError::RpcError("Jupiter response exceeded maximum size".to_string())
        }
        FetchError::Parse(e) => {
            KoraError::RpcError(format!("Failed to parse Jupiter response: {}", sanitize_error!(e)))
        }
    }
}

pub struct JupiterPriceOracle {
    api_url: String,
    api_key: String,
}

impl JupiterPriceOracle {
    pub fn new() -> Result<Self, KoraError> {
        let api_key = get_jupiter_api_key().ok_or_else(|| {
            log::error!("Jupiter API key not found. Set JUPITER_API_KEY environment variable.");
            KoraError::ConfigError(
                "Jupiter API key not found. Set JUPITER_API_KEY environment variable".to_string(),
            )
        })?;

        let api_url = Self::build_price_api_url(JUPITER_API_URL);

        Ok(Self { api_url, api_key })
    }

    fn build_price_api_url(base_url: &str) -> String {
        let trimmed = base_url.trim_end_matches('/');
        format!("{trimmed}/price/v3")
    }
}

#[async_trait::async_trait]
impl PriceOracle for JupiterPriceOracle {
    async fn get_price(
        &self,
        client: &Client,
        mint_address: &str,
    ) -> Result<TokenPrice, KoraError> {
        let prices = self.get_prices(client, &[mint_address.to_string()]).await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::RpcError(format!("No price data from Jupiter for mint {mint_address}"))
        })
    }

    async fn get_prices(
        &self,
        client: &Client,
        mint_addresses: &[String],
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        if mint_addresses.is_empty() {
            return Ok(HashMap::new());
        }

        self.fetch_prices_from_url(client, &self.api_url, mint_addresses, &self.api_key).await
    }
}

impl JupiterPriceOracle {
    async fn fetch_prices_from_url(
        &self,
        client: &Client,
        api_url: &str,
        mint_addresses: &[String],
        api_key: &str,
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        if mint_addresses.is_empty() {
            return Ok(HashMap::new());
        }

        let ids = mints_with_sol_first(mint_addresses).join(",");

        let url = format!("{api_url}?ids={ids}");

        let jupiter_response: JupiterResponse =
            fetch_json(client.get(&url).header(JUPITER_AUTH_HEADER, api_key), None)
                .await
                .map_err(jupiter_error)?;

        let quotes = jupiter_response
            .iter()
            .map(|(mint, data)| {
                let quote = UsdQuote {
                    usd: data.usd_price,
                    updated_at: None,
                    block_id: Some(data.block_id),
                };
                (mint.as_str(), quote)
            })
            .collect();

        to_sol_prices(PriceSource::Jupiter, mint_addresses, &quotes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constant::SOL_MINT;
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serial_test::serial;

    const JUP_MINT: &str = "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";

    fn oracle_at(api_url: String) -> JupiterPriceOracle {
        JupiterPriceOracle { api_url, api_key: "test-api-key".to_string() }
    }

    async fn fetch_jup(
        status: usize,
        body: &str,
    ) -> (String, Result<HashMap<String, TokenPrice>, KoraError>) {
        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_query(Matcher::Any)
            .with_status(status)
            .with_body(body)
            .create_async()
            .await;
        let result = oracle_at(format!("{}/price/v3", server.url()))
            .get_prices(&Client::new(), &[JUP_MINT.to_string()])
            .await;
        (server.url(), result)
    }

    #[tokio::test]
    async fn test_jupiter_returns_sol_relative_price_with_older_block_id() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/price/v3")
            .match_query(Matcher::UrlEncoded("ids".into(), format!("{SOL_MINT},{JUP_MINT}")))
            .match_header("x-api-key", "test-api-key")
            .with_body(format!(
                r#"{{"{SOL_MINT}":{{"usdPrice":200.0,"blockId":1000,"decimals":9}},"{JUP_MINT}":{{"usdPrice":1.0,"blockId":900,"decimals":6}}}}"#
            ))
            .expect(1)
            .create_async()
            .await;

        let price = oracle_at(format!("{}/price/v3", server.url()))
            .get_price(&Client::new(), JUP_MINT)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(price.price, Decimal::new(5, 3));
        assert_eq!(price.block_id, Some(900));
        assert_eq!(price.updated_at, None);
        assert_eq!(price.source, PriceSource::Jupiter);
        assert_eq!(price.confidence, 0.95);
    }

    #[tokio::test]
    async fn test_jupiter_request_failure_message() {
        let result = oracle_at("http://127.0.0.1:1/price/v3".to_string())
            .get_prices(&Client::new(), &[JUP_MINT.to_string()])
            .await;

        assert_eq!(
            result.err(),
            Some(KoraError::RpcError(
                "Jupiter API request failed: error sending request for url \
                 (http://127.0.0.1:1[REDACTED_PATH])"
                    .to_string()
            ))
        );
    }

    #[tokio::test]
    async fn test_jupiter_error_status_message_omits_body() {
        let (_, result) = fetch_jup(500, "upstream detail").await;

        assert_eq!(
            result.err(),
            Some(KoraError::RpcError("Jupiter API error: 500 Internal Server Error".to_string()))
        );
    }

    #[tokio::test]
    async fn test_jupiter_parse_failure_message() {
        let body = format!(
            r#"{{"{SOL_MINT}":{{"usdPrice":100.0,"blockId":1,"decimals":9}},"{JUP_MINT}":{{"usdPrice":1.0,"blockId":1}}}}"#
        );

        let (_, result) = fetch_jup(200, &body).await;

        assert!(matches!(
            result.err(),
            Some(KoraError::RpcError(msg)) if msg.starts_with("Failed to parse Jupiter response: missing field `decimals`")
        ));
    }

    #[tokio::test]
    async fn test_jupiter_missing_sol_is_reported_before_missing_mint() {
        let (_, result) = fetch_jup(200, "{}").await;

        assert_eq!(
            result.err(),
            Some(KoraError::RpcError("No SOL price data from Jupiter".to_string()))
        );
    }

    #[test]
    #[serial]
    fn test_new_fails_without_api_key() {
        std::env::remove_var("JUPITER_API_KEY");
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = None;
        }

        let result = JupiterPriceOracle::new();
        assert!(result.is_err());
        assert!(matches!(result.err(), Some(KoraError::ConfigError(_))));
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_price_fetch_with_api_key() {
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = Some("test-api-key".to_string());
        }

        let mock_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9,
                "priceChange24h": 2.5
            },
            "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN": {
                "usdPrice": 0.532,
                "blockId": 12345,
                "decimals": 6,
                "priceChange24h": -1.2
            }
        }"#;

        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "test-api-key")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create();

        let client = Client::new();
        let mut oracle = JupiterPriceOracle::new().unwrap();
        oracle.api_url = format!("{}/price/v3", server.url());

        let result = oracle.get_price(&client, "So11111111111111111111111111111111111111112").await;
        assert!(result.is_ok());
        let price = result.unwrap();
        assert_eq!(price.price, Decimal::from(1));
        assert_eq!(price.source, PriceSource::Jupiter);
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_missing_price_data_returns_error() {
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = Some("test-api-key".to_string());
        }

        let no_price_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9,
                "priceChange24h": 2.5
            }
        }"#;

        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "test-api-key")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(no_price_response)
            .create();

        let client = Client::new();
        let mut oracle = JupiterPriceOracle::new().unwrap();
        oracle.api_url = format!("{}/price/v3", server.url());

        let result = oracle.get_price(&client, "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN").await;
        assert!(result.is_err());
        assert_eq!(
            result.err(),
            Some(KoraError::RpcError(
                "No price data from Jupiter for mint JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN"
                    .to_string()
            ))
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_rate_limit_429() {
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = Some("test-api-key".to_string());
        }

        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "test-api-key")
            .match_query(Matcher::Any)
            .with_status(429)
            .with_body("Too Many Requests")
            .create();

        let client = Client::new();
        let mut oracle = JupiterPriceOracle::new().unwrap();
        oracle.api_url = format!("{}/price/v3", server.url());

        let result = oracle
            .get_prices(&client, &["So11111111111111111111111111111111111111112".to_string()])
            .await;
        assert!(result.is_err());
        assert_eq!(result.err(), Some(KoraError::RateLimitExceeded));
    }
    #[tokio::test]
    #[serial]
    async fn test_jupiter_price_exceeds_max_bounds() {
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = Some("test-api-key".to_string());
        }

        let mock_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9,
                "priceChange24h": 2.5
            },
            "TokenMintExceedsMaxBounds1111111111111111": {
                "usdPrice": 9999999.0,
                "blockId": 12345,
                "decimals": 6,
                "priceChange24h": 0.0
            }
        }"#;

        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "test-api-key")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create();

        let client = Client::new();
        let mut oracle = JupiterPriceOracle::new().unwrap();
        oracle.api_url = format!("{}/price/v3", server.url());

        let result = oracle
            .get_prices(&client, &["TokenMintExceedsMaxBounds1111111111111111".to_string()])
            .await;
        assert!(result.is_err());
        assert!(
            matches!(result.err(), Some(KoraError::RpcError(msg)) if msg.contains("exceeds reasonable bounds"))
        );
    }
    #[tokio::test]
    #[serial]
    async fn test_jupiter_price_below_min_bounds() {
        {
            let mut api_key_guard = GLOBAL_JUPITER_API_KEY.write();
            *api_key_guard = Some("test-api-key".to_string());
        }

        let mock_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9,
                "priceChange24h": 2.5
            },
            "TokenMintBelowMinBounds11111111111111111111": {
                "usdPrice": 0.0000000001,
                "blockId": 12345,
                "decimals": 6,
                "priceChange24h": 0.0
            }
        }"#;

        let mut server = Server::new_async().await;
        let _m = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "test-api-key")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .create();

        let client = Client::new();
        let mut oracle = JupiterPriceOracle::new().unwrap();
        oracle.api_url = format!("{}/price/v3", server.url());

        let result = oracle
            .get_prices(&client, &["TokenMintBelowMinBounds11111111111111111111".to_string()])
            .await;
        assert!(result.is_err());
        assert!(
            matches!(result.err(), Some(KoraError::RpcError(msg)) if msg.contains("below reasonable bounds"))
        );
    }
}
