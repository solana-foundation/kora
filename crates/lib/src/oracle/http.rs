use super::{validate_usd_price, PriceOracle, PriceSource, TokenPrice};
use crate::{
    config::CustomPriceSourceConfig, constant::SOL_MINT, error::KoraError, sanitize_error,
};
use reqwest::{
    header::{HeaderName, HeaderValue},
    Client, StatusCode,
};
use rust_decimal::Decimal;
use serde_json::Value;
use std::collections::HashMap;
use url::{Host, Url};

const HTTP_ORACLE_DEFAULT_CONFIDENCE: f64 = 0.95;

const MINTS_PLACEHOLDER: &str = "{mints}";
const MINT_PLACEHOLDER: &str = "{mint}";

const COINGECKO_PRO_API_KEY_ENV: &str = "COINGECKO_API_KEY";
const COINGECKO_DEMO_API_KEY_ENV: &str = "COINGECKO_DEMO_API_KEY";
const COINGECKO_PRO_API_URL: &str = "https://pro-api.coingecko.com/api/v3";
const COINGECKO_DEMO_API_URL: &str = "https://api.coingecko.com/api/v3";
const COINGECKO_PRO_AUTH_HEADER: &str = "x-cg-pro-api-key";
const COINGECKO_DEMO_AUTH_HEADER: &str = "x-cg-demo-api-key";

enum PriceUrl {
    Batch(String),
    PerMint(String),
}

pub struct HttpPriceOracle {
    source: PriceSource,
    url: PriceUrl,
    price_pointer: String,
    updated_at_pointer: Option<String>,
    auth: Option<(HeaderName, HeaderValue)>,
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn check_pointer(field: &str, pointer: &str) -> Result<(), KoraError> {
    if pointer.starts_with('/') && pointer.contains(MINT_PLACEHOLDER) {
        return Ok(());
    }
    Err(KoraError::ConfigError(format!(
        "custom_price_source.{field} must start with / and contain {MINT_PLACEHOLDER}"
    )))
}

fn parse_auth(header: &str, key: String) -> Result<(HeaderName, HeaderValue), KoraError> {
    let name = HeaderName::from_bytes(header.as_bytes()).map_err(|_| {
        KoraError::ConfigError(format!(
            "custom_price_source.api_key_header {header:?} is not a valid header name"
        ))
    })?;
    let mut value = HeaderValue::from_str(&key).map_err(|_| {
        KoraError::ConfigError("price API key is not a valid header value".to_string())
    })?;
    value.set_sensitive(true);
    Ok((name, value))
}

impl HttpPriceOracle {
    pub fn coingecko() -> Result<Self, KoraError> {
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

        Ok(Self {
            source: PriceSource::CoinGecko,
            url: PriceUrl::Batch(format!(
                "{base_url}/simple/token_price/solana?contract_addresses={MINTS_PLACEHOLDER}&vs_currencies=usd&include_last_updated_at=true"
            )),
            price_pointer: format!("/{MINT_PLACEHOLDER}/usd"),
            updated_at_pointer: Some(format!("/{MINT_PLACEHOLDER}/last_updated_at")),
            auth: Some(parse_auth(header, key)?),
        })
    }

    pub fn custom(config: &CustomPriceSourceConfig) -> Result<Self, KoraError> {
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
            source: PriceSource::Custom,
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

        let response = request.send().await.map_err(|e| {
            KoraError::RpcError(format!(
                "{:?} price API request failed: {}",
                self.source,
                sanitize_error!(e.without_url())
            ))
        })?;

        match response.status() {
            status if status.is_success() => {}
            StatusCode::TOO_MANY_REQUESTS => return Err(KoraError::RateLimitExceeded),
            status => {
                return Err(KoraError::RpcError(format!(
                    "{:?} price API error: {status}",
                    self.source
                )))
            }
        }

        response.json().await.map_err(|e| {
            KoraError::RpcError(format!(
                "Failed to parse {:?} price response: {}",
                self.source,
                sanitize_error!(e.without_url())
            ))
        })
    }

    fn read_usd_quote(&self, body: &Value, mint: &str) -> Result<(f64, Option<i64>), KoraError> {
        let pointer = self.price_pointer.replace(MINT_PLACEHOLDER, mint);
        let price = match body.pointer(&pointer) {
            Some(Value::Number(number)) => number.as_f64(),
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            log::error!("No price data for mint {mint} from {:?}", self.source);
            KoraError::RpcError(format!("No price data from {:?} for mint {mint}", self.source))
        })?;
        validate_usd_price(price, mint)?;

        let Some(pointer) = &self.updated_at_pointer else {
            return Ok((price, None));
        };
        let updated_at = match body.pointer(&pointer.replace(MINT_PLACEHOLDER, mint)) {
            Some(Value::Number(number)) => number.as_i64(),
            Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
            _ => None,
        }
        .ok_or_else(|| {
            log::error!("No price update time for mint {mint} from {:?}", self.source);
            KoraError::RpcError(format!(
                "No price update time from {:?} for mint {mint}",
                self.source
            ))
        })?;
        Ok((price, Some(updated_at)))
    }

    async fn fetch_usd_quotes(
        &self,
        client: &Client,
        mints: &[&str],
    ) -> Result<HashMap<String, (f64, Option<i64>)>, KoraError> {
        let mut prices = HashMap::new();
        match &self.url {
            PriceUrl::Batch(url) => {
                let body = self
                    .fetch_json(client, &url.replace(MINTS_PLACEHOLDER, &mints.join(",")))
                    .await?;
                for mint in mints {
                    prices.insert(mint.to_string(), self.read_usd_quote(&body, mint)?);
                }
            }
            PriceUrl::PerMint(url) => {
                for mint in mints {
                    let body =
                        self.fetch_json(client, &url.replace(MINT_PLACEHOLDER, mint)).await?;
                    prices.insert(mint.to_string(), self.read_usd_quote(&body, mint)?);
                }
            }
        }
        Ok(prices)
    }
}

#[async_trait::async_trait]
impl PriceOracle for HttpPriceOracle {
    async fn get_price(
        &self,
        client: &Client,
        mint_address: &str,
    ) -> Result<TokenPrice, KoraError> {
        let prices = self.get_prices(client, &[mint_address.to_string()]).await?;

        prices.get(mint_address).cloned().ok_or_else(|| {
            KoraError::RpcError(format!(
                "No price data from {:?} for mint {mint_address}",
                self.source
            ))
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

        let mut mints = vec![SOL_MINT];
        for mint in mint_addresses {
            if !mints.contains(&mint.as_str()) {
                mints.push(mint);
            }
        }
        let quotes = self.fetch_usd_quotes(client, &mints).await?;

        let (sol_usd, sol_updated_at) = quotes[SOL_MINT];
        let sol_usd = Decimal::from_f64_retain(sol_usd).ok_or_else(|| {
            KoraError::RpcError(format!("Invalid SOL price from {:?}", self.source))
        })?;

        mint_addresses
            .iter()
            .map(|mint| {
                let (token_usd, token_updated_at) = quotes[mint.as_str()];
                let token_usd = Decimal::from_f64_retain(token_usd).ok_or_else(|| {
                    KoraError::RpcError(format!("Invalid token price for mint {mint}"))
                })?;
                Ok((
                    mint.clone(),
                    TokenPrice {
                        price: token_usd / sol_usd,
                        confidence: HTTP_ORACLE_DEFAULT_CONFIDENCE,
                        source: self.source.clone(),
                        block_id: None,
                        updated_at: token_updated_at.min(sol_updated_at),
                    },
                ))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};
    use serial_test::serial;

    const TOKEN_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    const TEST_KEY_ENV: &str = "KORA_TEST_HTTP_ORACLE_API_KEY";

    fn custom_oracle(url: String, price_pointer: &str) -> HttpPriceOracle {
        HttpPriceOracle::custom(&CustomPriceSourceConfig {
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

    async fn fetch_token_price(
        server: &Server,
        oracle_auth: Option<(&str, &str)>,
    ) -> Result<TokenPrice, KoraError> {
        let oracle = HttpPriceOracle::custom(&CustomPriceSourceConfig {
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
        let oracle = HttpPriceOracle::custom(&CustomPriceSourceConfig {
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
        for body in
            [missing, timestamped_body("900", "900.5"), timestamped_body("900", r#""soon""#)]
        {
            let result = fetch_timestamped_price(body.clone()).await;

            assert_eq!(
                result.err(),
                Some(KoraError::RpcError(format!(
                    "No price update time from Custom for mint {TOKEN_MINT}"
                ))),
                "{body}"
            );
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
    async fn test_missing_mint_errors() {
        let mut server = Server::new_async().await;
        let _mock =
            serve_batch(&mut server, 200, format!(r#"{{"{SOL_MINT}":{{"usd":100}}}}"#)).await;

        let result = fetch_token_price(&server, None).await;

        assert_eq!(
            result.err(),
            Some(KoraError::RpcError(format!("No price data from Custom for mint {TOKEN_MINT}")))
        );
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

    fn coingecko_with_env(
        pro: Option<&str>,
        demo: Option<&str>,
    ) -> Result<HttpPriceOracle, KoraError> {
        for (name, value) in [(COINGECKO_PRO_API_KEY_ENV, pro), (COINGECKO_DEMO_API_KEY_ENV, demo)]
        {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        let result = HttpPriceOracle::coingecko();
        std::env::remove_var(COINGECKO_PRO_API_KEY_ENV);
        std::env::remove_var(COINGECKO_DEMO_API_KEY_ENV);
        result
    }

    fn request_target(oracle: &HttpPriceOracle) -> (String, String, String) {
        let PriceUrl::Batch(url) = &oracle.url else { panic!("CoinGecko uses one request") };
        let (header, key) = oracle.auth.as_ref().expect("CoinGecko sends a key");
        (url.clone(), header.to_string(), key.to_str().unwrap().to_string())
    }

    #[test]
    #[serial]
    fn test_coingecko_pro_key_wins() {
        let oracle = coingecko_with_env(Some("pro-key"), Some("demo-key")).unwrap();

        let (url, header, key) = request_target(&oracle);
        assert_eq!(
            url,
            "https://pro-api.coingecko.com/api/v3/simple/token_price/solana?contract_addresses={mints}&vs_currencies=usd&include_last_updated_at=true"
        );
        assert_eq!(oracle.updated_at_pointer.as_deref(), Some("/{mint}/last_updated_at"));
        assert_eq!((header.as_str(), key.as_str()), ("x-cg-pro-api-key", "pro-key"));
        assert_eq!(oracle.source, PriceSource::CoinGecko);
    }

    #[test]
    #[serial]
    fn test_coingecko_demo_key_uses_demo_host() {
        let oracle = coingecko_with_env(Some("  "), Some("demo-key")).unwrap();

        let (url, header, key) = request_target(&oracle);
        assert!(url.starts_with("https://api.coingecko.com/api/v3/simple/token_price/solana?"));
        assert_eq!((header.as_str(), key.as_str()), ("x-cg-demo-api-key", "demo-key"));
    }

    #[test]
    #[serial]
    fn test_coingecko_without_key_errors() {
        let result = coingecko_with_env(None, Some(""));

        assert!(matches!(result, Err(KoraError::ConfigError(_))));
    }
}
