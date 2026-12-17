use super::{
    common::{
        fetch_json, mints_with_sol_first, non_empty_env, parse_auth, to_sol_prices, ApiKeyHeader,
        UsdQuote,
    },
    PriceOracle, PriceSource, TokenPrice,
};
use crate::error::KoraError;
use reqwest::Client;
use serde::Deserialize;
use std::collections::HashMap;

const COINGECKO_PRO_API_KEY_ENV: &str = "COINGECKO_API_KEY";
const COINGECKO_DEMO_API_KEY_ENV: &str = "COINGECKO_DEMO_API_KEY";
const COINGECKO_PRO_API_URL: &str = "https://pro-api.coingecko.com/api/v3";
const COINGECKO_DEMO_API_URL: &str = "https://api.coingecko.com/api/v3";
const COINGECKO_PRO_AUTH_HEADER: &str = "x-cg-pro-api-key";
const COINGECKO_DEMO_AUTH_HEADER: &str = "x-cg-demo-api-key";

type CoinGeckoResponse = HashMap<String, CoinGeckoQuote>;

#[derive(Debug, Deserialize)]
struct CoinGeckoQuote {
    usd: Option<f64>,
    last_updated_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct CoinGeckoErrorBody {
    status: CoinGeckoErrorStatus,
}

#[derive(Debug, Deserialize)]
struct CoinGeckoErrorStatus {
    error_message: String,
}

pub struct CoinGeckoPriceOracle {
    base_url: String,
    auth: ApiKeyHeader,
}

fn error_message(body: &str) -> Option<String> {
    serde_json::from_str::<CoinGeckoErrorBody>(body).ok().map(|body| body.status.error_message)
}

fn usd_quote(response: &CoinGeckoResponse, mint: &str) -> Result<UsdQuote, KoraError> {
    let error = |message: String| {
        log::error!("{message}");
        KoraError::RpcError(message)
    };
    let quote = response.get(mint);
    let usd = quote.and_then(|quote| quote.usd).ok_or_else(|| {
        error(format!(
            "CoinGecko returned no price for mint {mint}; the token may not be listed on CoinGecko"
        ))
    })?;
    let updated_at = quote
        .and_then(|quote| quote.last_updated_at)
        .ok_or_else(|| error(format!("CoinGecko returned no last_updated_at for mint {mint}")))?;
    Ok(UsdQuote { usd, updated_at: Some(updated_at), block_id: None })
}

impl CoinGeckoPriceOracle {
    pub fn new() -> Result<Self, KoraError> {
        let (base_url, header, key) = if let Some(key) = non_empty_env(COINGECKO_PRO_API_KEY_ENV) {
            (COINGECKO_PRO_API_URL, COINGECKO_PRO_AUTH_HEADER, key)
        } else if let Some(key) = non_empty_env(COINGECKO_DEMO_API_KEY_ENV) {
            (COINGECKO_DEMO_API_URL, COINGECKO_DEMO_AUTH_HEADER, key)
        } else {
            return Err(KoraError::ConfigError(format!(
                "CoinGecko API key not found. Set {COINGECKO_PRO_API_KEY_ENV} (Pro plan) or \
                 {COINGECKO_DEMO_API_KEY_ENV} (Demo plan)"
            )));
        };

        Ok(Self { base_url: base_url.to_string(), auth: parse_auth(header, key)? })
    }
}

#[async_trait::async_trait]
impl PriceOracle for CoinGeckoPriceOracle {
    async fn get_price(
        &self,
        client: &Client,
        mint_address: &str,
    ) -> Result<TokenPrice, KoraError> {
        let prices = self.get_prices(client, &[mint_address.to_string()]).await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::RpcError(format!("No price data from CoinGecko for mint {mint_address}"))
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

        let mints = mints_with_sol_first(mint_addresses);
        let url = format!(
            "{}/simple/token_price/solana?contract_addresses={}&vs_currencies=usd&include_last_updated_at=true",
            self.base_url,
            mints.join(",")
        );
        let (name, value) = &self.auth;
        let response: CoinGeckoResponse =
            fetch_json(client.get(&url).header(name, value), Some(error_message))
                .await
                .map_err(|e| e.into_kora_error(&PriceSource::CoinGecko))?;
        let quotes = mints
            .into_iter()
            .map(|mint| Ok((mint, usd_quote(&response, mint)?)))
            .collect::<Result<_, KoraError>>()?;

        to_sol_prices(PriceSource::CoinGecko, mint_addresses, &quotes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constant::SOL_MINT;
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serial_test::serial;

    const TOKEN_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

    fn coingecko_with_env(
        pro: Option<&str>,
        demo: Option<&str>,
    ) -> Result<CoinGeckoPriceOracle, KoraError> {
        for (name, value) in [(COINGECKO_PRO_API_KEY_ENV, pro), (COINGECKO_DEMO_API_KEY_ENV, demo)]
        {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        let result = CoinGeckoPriceOracle::new();
        std::env::remove_var(COINGECKO_PRO_API_KEY_ENV);
        std::env::remove_var(COINGECKO_DEMO_API_KEY_ENV);
        result
    }

    fn plan(oracle: &CoinGeckoPriceOracle) -> (&str, String, String) {
        let (header, key) = &oracle.auth;
        (oracle.base_url.as_str(), header.to_string(), key.to_str().unwrap().to_string())
    }

    fn oracle_at(server: &Server) -> CoinGeckoPriceOracle {
        CoinGeckoPriceOracle {
            base_url: server.url(),
            auth: parse_auth(COINGECKO_DEMO_AUTH_HEADER, "demo-key".to_string()).unwrap(),
        }
    }

    async fn serve(server: &mut Server, status: usize, body: &str) -> mockito::Mock {
        server
            .mock("GET", "/simple/token_price/solana")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded(
                    "contract_addresses".into(),
                    format!("{SOL_MINT},{TOKEN_MINT}"),
                ),
                Matcher::UrlEncoded("vs_currencies".into(), "usd".into()),
                Matcher::UrlEncoded("include_last_updated_at".into(), "true".into()),
            ]))
            .match_header(COINGECKO_DEMO_AUTH_HEADER, "demo-key")
            .with_status(status)
            .with_body(body)
            .create_async()
            .await
    }

    async fn fetch_token_price(status: usize, body: &str) -> Result<TokenPrice, KoraError> {
        let mut server = Server::new_async().await;
        let mock = serve(&mut server, status, body).await;
        let result = oracle_at(&server).get_price(&Client::new(), TOKEN_MINT).await;
        mock.assert_async().await;
        result
    }

    #[test]
    #[serial]
    fn test_coingecko_pro_key_wins() {
        let oracle = coingecko_with_env(Some("pro-key"), Some("demo-key")).unwrap();

        let (base_url, header, key) = plan(&oracle);
        assert_eq!(base_url, "https://pro-api.coingecko.com/api/v3");
        assert_eq!((header.as_str(), key.as_str()), ("x-cg-pro-api-key", "pro-key"));
    }

    #[test]
    #[serial]
    fn test_coingecko_demo_key_uses_demo_host() {
        let oracle = coingecko_with_env(Some("  "), Some("demo-key")).unwrap();

        let (base_url, header, key) = plan(&oracle);
        assert_eq!(base_url, "https://api.coingecko.com/api/v3");
        assert_eq!((header.as_str(), key.as_str()), ("x-cg-demo-api-key", "demo-key"));
    }

    #[test]
    #[serial]
    fn test_coingecko_without_key_errors() {
        let result = coingecko_with_env(None, Some(""));

        assert!(matches!(result, Err(KoraError::ConfigError(_))));
    }

    #[tokio::test]
    async fn test_returns_sol_relative_price_with_older_update_time() {
        let body = format!(
            r#"{{"{SOL_MINT}":{{"usd":200.0,"last_updated_at":1000}},"{TOKEN_MINT}":{{"usd":1.0,"last_updated_at":900}}}}"#
        );

        let price = fetch_token_price(200, &body).await.unwrap();

        assert_eq!(price.price, Decimal::new(5, 3));
        assert_eq!(price.updated_at, Some(900));
        assert_eq!(price.source, PriceSource::CoinGecko);
        assert_eq!(price.block_id, None);
        assert_eq!(price.confidence, 0.95);
    }

    #[tokio::test]
    async fn test_error_body_message_is_omitted_from_rpc_error() {
        let limit = "Number of contract addresses in the request exceeds the allowed limit of 1 contract address.";
        let cases = [
            (
                400,
                format!(
                    r#"{{"timestamp":"2026-12-17T00:00:00Z","error_code":10012,"status":{{"error_message":"{limit}"}}}}"#
                ),
                Some(limit),
                "CoinGecko price API error: 400 Bad Request",
            ),
            (
                403,
                r#"{"status":{"error_code":403,"error_message":"Please add a descriptive User-Agent"}}"#
                    .to_string(),
                Some("Please add a descriptive User-Agent"),
                "CoinGecko price API error: 403 Forbidden",
            ),
            (
                500,
                "upstream unavailable".to_string(),
                None,
                "CoinGecko price API error: 500 Internal Server Error",
            ),
        ];
        for (status, body, logged_detail, expected) in cases {
            assert_eq!(error_message(&body).as_deref(), logged_detail);

            let result = fetch_token_price(status, &body).await;

            assert_eq!(result.err(), Some(KoraError::RpcError(expected.to_string())), "{body}");
        }
    }

    #[tokio::test]
    async fn test_rate_limit_maps_to_rate_limit_exceeded() {
        let result = fetch_token_price(429, "").await;

        assert_eq!(result.err(), Some(KoraError::RateLimitExceeded));
    }

    #[tokio::test]
    async fn test_unlisted_mint_errors() {
        let sol = format!(r#""{SOL_MINT}":{{"usd":100,"last_updated_at":900}}"#);
        for body in [format!("{{{sol}}}"), format!(r#"{{{sol},"{TOKEN_MINT}":{{}}}}"#)] {
            let result = fetch_token_price(200, &body).await;

            assert_eq!(
                result.err(),
                Some(KoraError::RpcError(format!(
                    "CoinGecko returned no price for mint {TOKEN_MINT}; the token may not be listed on CoinGecko"
                ))),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn test_missing_last_updated_at_errors() {
        let body = format!(
            r#"{{"{SOL_MINT}":{{"usd":100,"last_updated_at":900}},"{TOKEN_MINT}":{{"usd":1}}}}"#
        );

        let result = fetch_token_price(200, &body).await;

        assert_eq!(
            result.err(),
            Some(KoraError::RpcError(format!(
                "CoinGecko returned no last_updated_at for mint {TOKEN_MINT}"
            )))
        );
    }
}
