use super::{
    common::{
        fetch_json, mints_with_sol_first, non_empty_env, parse_auth, to_sol_prices, ApiKeyHeader,
        UsdQuote,
    },
    PriceOracle, PriceSource, TokenPrice,
};
use crate::{config::CustomPriceSourceConfig, constant::SOL_MINT, error::KoraError};
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use url::{Host, Url};

const MINTS_PLACEHOLDER: &str = "{mints}";
const MINT_PLACEHOLDER: &str = "{mint}";

enum PriceUrl {
    Batch(String),
    PerMint(String),
}

pub struct CustomPriceOracle {
    url: PriceUrl,
    price_pointer: String,
    updated_at_pointer: Option<String>,
    auth: Option<ApiKeyHeader>,
}

fn check_pointer(field: &str, pointer: &str) -> Result<(), KoraError> {
    if pointer.starts_with('/') && pointer.contains(MINT_PLACEHOLDER) {
        return Ok(());
    }
    Err(KoraError::ConfigError(format!(
        "custom_price_source.{field} must start with / and contain {MINT_PLACEHOLDER}"
    )))
}

fn read_pointer<T>(
    body: &Value,
    field: &str,
    pointer: &str,
    mint: &str,
    parse: fn(&Value) -> Option<T>,
    expected: &str,
) -> Result<T, KoraError> {
    let pointer = pointer.replace(MINT_PLACEHOLDER, mint);
    let error = |problem: &str| {
        log::error!("custom_price_source.{field} {pointer:?} {problem}");
        KoraError::RpcError(format!("Invalid Custom price response for mint {mint}"))
    };
    let value = body.pointer(&pointer).ok_or_else(|| error("not found in response"))?;
    parse(value).ok_or_else(|| error(expected))
}

fn parse_price(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn parse_unix_seconds(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

impl CustomPriceOracle {
    pub fn new(config: &CustomPriceSourceConfig) -> Result<Self, KoraError> {
        let url =
            match (config.url.contains(MINTS_PLACEHOLDER), config.url.contains(MINT_PLACEHOLDER)) {
                (true, false) => PriceUrl::Batch(config.url.clone()),
                (false, true) => PriceUrl::PerMint(config.url.clone()),
                _ => {
                    return Err(KoraError::ConfigError(format!(
                    "custom_price_source.url must contain exactly one of {MINTS_PLACEHOLDER} or \
                     {MINT_PLACEHOLDER}"
                )))
                }
            };

        let sample = Self::sample_url(&url)?;
        let loopback = match sample.host() {
            Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => {
                return Err(KoraError::ConfigError(
                    "custom_price_source.url must be an http or https URL".to_string(),
                ))
            }
        };
        match sample.scheme() {
            "https" => {}
            "http" if loopback => {}
            "http" => {
                return Err(KoraError::ConfigError(
                    "custom_price_source.url must use https unless the host is loopback"
                        .to_string(),
                ))
            }
            _ => {
                return Err(KoraError::ConfigError(
                    "custom_price_source.url must be an http or https URL".to_string(),
                ))
            }
        }

        check_pointer("price_pointer", &config.price_pointer)?;
        if let Some(pointer) = &config.updated_at_pointer {
            check_pointer("updated_at_pointer", pointer)?;
        }

        let auth = match (&config.api_key_header, &config.api_key_env) {
            (None, None) => None,
            (Some(header), Some(env)) => {
                let key = non_empty_env(env).ok_or_else(|| {
                    KoraError::ConfigError(format!(
                        "{env} environment variable not set. Required by custom_price_source.api_key_env"
                    ))
                })?;
                Some(parse_auth(header, key)?)
            }
            _ => {
                return Err(KoraError::ConfigError(
                    "custom_price_source.api_key_header and api_key_env must be set together"
                        .to_string(),
                ))
            }
        };

        Ok(Self {
            url,
            price_pointer: config.price_pointer.clone(),
            updated_at_pointer: config.updated_at_pointer.clone(),
            auth,
        })
    }

    fn sample_url(url: &PriceUrl) -> Result<Url, KoraError> {
        let sample = match url {
            PriceUrl::Batch(url) => url.replace(MINTS_PLACEHOLDER, SOL_MINT),
            PriceUrl::PerMint(url) => url.replace(MINT_PLACEHOLDER, SOL_MINT),
        };
        Url::parse(&sample).map_err(|_| {
            KoraError::ConfigError("custom_price_source.url is not a valid URL".to_string())
        })
    }

    async fn fetch_json(&self, client: &Client, url: &str) -> Result<Value, KoraError> {
        let mut request = client.get(url);
        if let Some((name, value)) = &self.auth {
            request = request.header(name, value);
        }
        fetch_json(request, None).await.map_err(|e| e.into_kora_error(&PriceSource::Custom))
    }

    fn usd_quote(&self, body: &Value, mint: &str) -> Result<UsdQuote, KoraError> {
        let usd = read_pointer(
            body,
            "price_pointer",
            &self.price_pointer,
            mint,
            parse_price,
            "is not a number",
        )?;
        let updated_at = match &self.updated_at_pointer {
            None => None,
            Some(pointer) => Some(read_pointer(
                body,
                "updated_at_pointer",
                pointer,
                mint,
                parse_unix_seconds,
                "is not a whole number of unix seconds",
            )?),
        };
        Ok(UsdQuote { usd, updated_at, block_id: None })
    }
}

#[async_trait::async_trait]
impl PriceOracle for CustomPriceOracle {
    async fn get_price(
        &self,
        client: &Client,
        mint_address: &str,
    ) -> Result<TokenPrice, KoraError> {
        let prices = self.get_prices(client, &[mint_address.to_string()]).await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::RpcError(format!("No price data from Custom for mint {mint_address}"))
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
        let mut quotes = HashMap::new();
        match &self.url {
            PriceUrl::Batch(url) => {
                let body = self
                    .fetch_json(client, &url.replace(MINTS_PLACEHOLDER, &mints.join(",")))
                    .await?;
                for mint in mints {
                    quotes.insert(mint, self.usd_quote(&body, mint)?);
                }
            }
            PriceUrl::PerMint(url) => {
                for mint in mints {
                    let body =
                        self.fetch_json(client, &url.replace(MINT_PLACEHOLDER, mint)).await?;
                    quotes.insert(mint, self.usd_quote(&body, mint)?);
                }
            }
        }

        to_sol_prices(PriceSource::Custom, mint_addresses, &quotes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};
    use rust_decimal::Decimal;
    use serial_test::serial;

    const TOKEN_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    const TEST_KEY_ENV: &str = "KORA_TEST_CUSTOM_ORACLE_API_KEY";

    fn custom_oracle(url: String, price_pointer: &str) -> CustomPriceOracle {
        CustomPriceOracle::new(&CustomPriceSourceConfig {
            url,
            price_pointer: price_pointer.to_string(),
            api_key_header: None,
            api_key_env: None,
            updated_at_pointer: None,
        })
        .unwrap()
    }

    fn batch_body(sol_usd: &str, token_usd: &str) -> String {
        format!(r#"{{"{SOL_MINT}":{{"usd":{sol_usd}}},"{TOKEN_MINT}":{{"usd":{token_usd}}}}}"#)
    }

    async fn serve_batch(server: &mut Server, status: usize, body: String) -> mockito::Mock {
        server
            .mock("GET", "/prices")
            .match_query(Matcher::UrlEncoded("ids".into(), format!("{SOL_MINT},{TOKEN_MINT}")))
            .with_status(status)
            .with_body(body)
            .create_async()
            .await
    }

    #[tokio::test]
    async fn test_shared_client_sends_kora_user_agent() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/prices")
            .match_query(Matcher::Any)
            .match_header("user-agent", Matcher::Regex("^kora/".into()))
            .with_body(batch_body("100.0", "1.0"))
            .create_async()
            .await;
        let oracle = crate::oracle::RetryingPriceOracle::new(
            1,
            std::time::Duration::from_millis(1),
            std::sync::Arc::new(custom_oracle(
                format!("{}/prices?ids={{mints}}", server.url()),
                "/{mint}/usd",
            )),
        );

        oracle.get_token_price(TOKEN_MINT).await.unwrap();
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn test_shared_client_does_not_follow_redirects() {
        let mut target = Server::new_async().await;
        let target_mock = target
            .mock("GET", "/stolen")
            .with_body(batch_body("100.0", "1.0"))
            .expect(0)
            .create_async()
            .await;

        let mut server = Server::new_async().await;
        let _redirect = server
            .mock("GET", "/prices")
            .match_query(Matcher::Any)
            .with_status(302)
            .with_header("location", format!("{}/stolen", target.url()).as_str())
            .create_async()
            .await;

        let oracle = crate::oracle::RetryingPriceOracle::new(
            1,
            std::time::Duration::from_millis(1),
            std::sync::Arc::new(custom_oracle(
                format!("{}/prices?ids={{mints}}", server.url()),
                "/{mint}/usd",
            )),
        );

        let err = oracle.get_token_price(TOKEN_MINT).await.unwrap_err();
        target_mock.assert_async().await;
        assert_eq!(err, KoraError::RpcError("Custom price API error: 302 Found".to_string()));
    }

    async fn fetch_token_price(
        server: &Server,
        oracle_auth: Option<(&str, &str)>,
    ) -> Result<TokenPrice, KoraError> {
        let oracle = CustomPriceOracle::new(&CustomPriceSourceConfig {
            url: format!("{}/prices?ids={{mints}}", server.url()),
            price_pointer: "/{mint}/usd".to_string(),
            api_key_header: oracle_auth.map(|(header, _)| header.to_string()),
            api_key_env: oracle_auth.map(|(_, env)| env.to_string()),
            updated_at_pointer: None,
        })
        .unwrap();
        oracle.get_price(&Client::new(), TOKEN_MINT).await
    }

    #[tokio::test]
    async fn test_batch_url_returns_sol_relative_price_without_auth() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/prices")
            .match_query(Matcher::UrlEncoded("ids".into(), format!("{SOL_MINT},{TOKEN_MINT}")))
            .match_header("x-api-key", Matcher::Missing)
            .with_body(batch_body("200.0", "1.0"))
            .expect(1)
            .create_async()
            .await;

        let price = fetch_token_price(&server, None).await.unwrap();

        mock.assert_async().await;
        assert_eq!(price.price, Decimal::new(5, 3));
        assert_eq!(price.source, PriceSource::Custom);
        assert_eq!(price.block_id, None);
        assert_eq!(price.updated_at, None);
        assert_eq!(price.confidence, 0.95);
    }

    async fn fetch_timestamped_price(body: String) -> Result<TokenPrice, KoraError> {
        let mut server = Server::new_async().await;
        let _mock = serve_batch(&mut server, 200, body).await;
        let oracle = CustomPriceOracle::new(&CustomPriceSourceConfig {
            url: format!("{}/prices?ids={{mints}}", server.url()),
            price_pointer: "/{mint}/usd".to_string(),
            api_key_header: None,
            api_key_env: None,
            updated_at_pointer: Some("/{mint}/last_updated_at".to_string()),
        })
        .unwrap();
        oracle.get_price(&Client::new(), TOKEN_MINT).await
    }

    fn timestamped_body(sol_updated_at: &str, token_updated_at: &str) -> String {
        format!(
            r#"{{"{SOL_MINT}":{{"usd":100,"last_updated_at":{sol_updated_at}}},"{TOKEN_MINT}":{{"usd":1,"last_updated_at":{token_updated_at}}}}}"#
        )
    }

    #[tokio::test]
    async fn test_updated_at_is_the_older_of_token_and_sol() {
        for (sol_updated_at, token_updated_at) in [("900", r#""1000""#), ("1000", "900")] {
            let price = fetch_timestamped_price(timestamped_body(sol_updated_at, token_updated_at))
                .await
                .unwrap();

            assert_eq!(
                price.updated_at,
                Some(900),
                "sol {sol_updated_at}, token {token_updated_at}"
            );
        }
    }

    #[tokio::test]
    async fn test_missing_or_invalid_updated_at_errors() {
        let missing = format!(
            r#"{{"{SOL_MINT}":{{"usd":100,"last_updated_at":900}},"{TOKEN_MINT}":{{"usd":1}}}}"#
        );
        let expected = format!("Invalid Custom price response for mint {TOKEN_MINT}");
        for body in
            [missing, timestamped_body("900", "900.5"), timestamped_body("900", r#""soon""#)]
        {
            let result = fetch_timestamped_price(body.clone()).await;

            assert_eq!(result.err(), Some(KoraError::RpcError(expected.clone())), "{body}");
        }
    }

    #[tokio::test]
    async fn test_per_mint_url_requests_each_mint() {
        let mut server = Server::new_async().await;
        let sol = server
            .mock("GET", format!("/price/{SOL_MINT}").as_str())
            .with_body(format!(r#"{{"data":{{"{SOL_MINT}":{{"price":100}}}}}}"#))
            .expect(1)
            .create_async()
            .await;
        let token = server
            .mock("GET", format!("/price/{TOKEN_MINT}").as_str())
            .with_body(format!(r#"{{"data":{{"{TOKEN_MINT}":{{"price":2.5}}}}}}"#))
            .expect(1)
            .create_async()
            .await;
        let oracle =
            custom_oracle(format!("{}/price/{{mint}}", server.url()), "/data/{mint}/price");

        let price = oracle.get_price(&Client::new(), TOKEN_MINT).await.unwrap();

        sol.assert_async().await;
        token.assert_async().await;
        assert_eq!(price.price, Decimal::new(25, 3));
    }

    #[tokio::test]
    async fn test_sol_is_requested_once() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/prices")
            .match_query(Matcher::UrlEncoded("ids".into(), SOL_MINT.into()))
            .with_body(format!(r#"{{"{SOL_MINT}":{{"usd":100}}}}"#))
            .expect(1)
            .create_async()
            .await;
        let oracle = custom_oracle(format!("{}/prices?ids={{mints}}", server.url()), "/{mint}/usd");

        let price = oracle.get_price(&Client::new(), SOL_MINT).await.unwrap();

        mock.assert_async().await;
        assert_eq!(price.price, Decimal::ONE);
    }

    #[tokio::test]
    async fn test_string_price_is_accepted() {
        let mut server = Server::new_async().await;
        let _mock = serve_batch(&mut server, 200, batch_body(r#""100""#, r#""0.5""#)).await;

        let price = fetch_token_price(&server, None).await.unwrap();

        assert_eq!(price.price, Decimal::new(5, 3));
    }

    #[tokio::test]
    async fn test_missing_or_non_numeric_price_omits_pointer_from_rpc_error() {
        let expected = format!("Invalid Custom price response for mint {TOKEN_MINT}");
        for body in [
            format!(r#"{{"{SOL_MINT}":{{"usd":100}}}}"#),
            batch_body("100", r#""cheap""#),
            batch_body("100", "null"),
        ] {
            let mut server = Server::new_async().await;
            let _mock = serve_batch(&mut server, 200, body.clone()).await;

            let result = fetch_token_price(&server, None).await;

            assert_eq!(result.err(), Some(KoraError::RpcError(expected.clone())), "{body}");
        }
    }

    #[tokio::test]
    async fn test_out_of_bounds_price_errors() {
        for token_usd in ["9999999.0", "0.0000000001", r#""NaN""#] {
            let mut server = Server::new_async().await;
            let _mock = serve_batch(&mut server, 200, batch_body("100", token_usd)).await;

            let result = fetch_token_price(&server, None).await;

            assert!(
                matches!(result, Err(KoraError::RpcError(_))),
                "{token_usd} should be rejected, got {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_rate_limit_maps_to_rate_limit_exceeded() {
        let mut server = Server::new_async().await;
        let _mock = serve_batch(&mut server, 429, String::new()).await;

        let result = fetch_token_price(&server, None).await;

        assert_eq!(result.err(), Some(KoraError::RateLimitExceeded));
    }

    #[tokio::test]
    #[serial]
    async fn test_configured_auth_header_is_sent() {
        std::env::set_var(TEST_KEY_ENV, "secret-key");
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/prices")
            .match_query(Matcher::Any)
            .match_header("x-api-key", "secret-key")
            .with_body(batch_body("100", "1"))
            .expect(1)
            .create_async()
            .await;

        let result = fetch_token_price(&server, Some(("x-api-key", TEST_KEY_ENV))).await;
        std::env::remove_var(TEST_KEY_ENV);

        mock.assert_async().await;
        assert!(result.is_ok());
    }
}
