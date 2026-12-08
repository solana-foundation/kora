use super::{PriceOracle, PriceSource, TokenPrice};
use crate::{
    constant::{JUPITER_API_URL, SOL_MINT},
    error::KoraError,
    sanitize_error,
    validator::math_validator,
};
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use reqwest::{Client, StatusCode};
use rust_decimal::Decimal;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};
use url::{Host, Url};

const JUPITER_AUTH_HEADER: &str = "x-api-key";
const JUPITER_API_KEY_ENV: &str = "JUPITER_API_KEY";
const JUPITER_API_URL_ENV: &str = "JUPITER_API_URL";

const JUPITER_DEFAULT_CONFIDENCE: f64 = 0.95;

const MAX_REASONABLE_PRICE: f64 = 1_000_000.0;
const MIN_REASONABLE_PRICE: f64 = 0.000_000_001;

static GLOBAL_JUPITER_API_KEY: Lazy<Arc<RwLock<Option<String>>>> =
    Lazy::new(|| Arc::new(RwLock::new(None)));

fn non_empty_trimmed(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub(crate) fn get_jupiter_api_key_from_env() -> Option<String> {
    std::env::var(JUPITER_API_KEY_ENV).ok().and_then(non_empty_trimmed)
}

pub(crate) fn get_jupiter_api_url_from_env() -> Result<Option<String>, String> {
    match std::env::var(JUPITER_API_URL_ENV) {
        Ok(value) => Ok(non_empty_trimmed(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(format!("Invalid {JUPITER_API_URL_ENV}: value is not valid UTF-8"))
        }
    }
}

/// Get the global Jupiter API key, falling back to environment variable
fn get_jupiter_api_key() -> Option<String> {
    let api_key_guard = GLOBAL_JUPITER_API_KEY.read();
    api_key_guard.clone().and_then(non_empty_trimmed).or_else(get_jupiter_api_key_from_env)
}

fn is_localhost(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => {
            domain.strip_suffix('.').unwrap_or(domain).eq_ignore_ascii_case("localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Parse and validate a `JUPITER_API_URL` override.
pub(crate) fn parse_jupiter_api_url(raw_url: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid {JUPITER_API_URL_ENV}: {e}"))?;

    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "Invalid {JUPITER_API_URL_ENV}: scheme must be http or https, got '{scheme}'"
        ));
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!("Invalid {JUPITER_API_URL_ENV}: URL must not contain credentials"));
    }

    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!(
            "Invalid {JUPITER_API_URL_ENV}: URL must not contain a query string or fragment"
        ));
    }

    Ok(parsed)
}

/// Return a warning if `JUPITER_API_URL` uses a non-HTTPS scheme for a non-localhost host.
pub(crate) fn jupiter_api_url_non_https_warning(url: &Url, has_api_key: bool) -> Option<String> {
    if url.scheme() == "https" || is_localhost(url) {
        return None;
    }

    let host = url.host_str().unwrap_or("<unknown>");
    let detail = if has_api_key {
        format!(
            "{JUPITER_API_KEY_ENV} will be sent over an unencrypted connection, and price \
             responses are vulnerable to tampering."
        )
    } else {
        "Price responses are vulnerable to tampering over an unencrypted connection.".to_string()
    };

    Some(format!(
        "{JUPITER_API_URL_ENV} uses non-HTTPS scheme '{}' for non-localhost host '{host}'. \
         {detail} Use https:// in production.",
        url.scheme()
    ))
}

/// Compute the price cache source segment for a normalized Jupiter price endpoint URL.
///
/// Returns `"jupiter"` for the default endpoint so existing cache keys remain unchanged,
/// and `"jupiter:<16-hex>"` for custom endpoints so nodes with different `JUPITER_API_URL`
/// overrides do not share cached prices.
fn jupiter_price_cache_scope_for_url(normalized_api_url: &str) -> String {
    let default_url = format!("{}/price/v3", JUPITER_API_URL.trim_end_matches('/'));
    if normalized_api_url == default_url {
        PriceSource::Jupiter.as_cache_key().to_string()
    } else {
        let digest = Sha256::digest(normalized_api_url.as_bytes());
        format!("{}:{}", PriceSource::Jupiter.as_cache_key(), hex::encode(&digest[..8]))
    }
}

/// Resolve the price cache source segment for `PriceSource::Jupiter` from `JUPITER_API_URL`.
pub(crate) fn resolve_jupiter_price_cache_scope() -> Result<String, KoraError> {
    let parsed = match get_jupiter_api_url_from_env().map_err(KoraError::ConfigError)? {
        Some(raw_url) => parse_jupiter_api_url(&raw_url).map_err(KoraError::ConfigError)?,
        None => parse_jupiter_api_url(JUPITER_API_URL).map_err(KoraError::ConfigError)?,
    };
    let normalized = JupiterPriceOracle::build_price_api_url(&parsed);
    Ok(jupiter_price_cache_scope_for_url(&normalized))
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

/// Price oracle backed by the Jupiter Price API v3 (or a custom `JUPITER_API_URL` override).
///
/// Direct callers passing their own `reqwest::Client` (outside `RetryingPriceOracle`) should
/// disable redirects via `reqwest::redirect::Policy::none()` when `JUPITER_API_KEY` is set so
/// cross-origin or HTTP-downgrade redirects cannot forward the `x-api-key` header.
pub struct JupiterPriceOracle {
    api_url: String,
    api_key: Option<String>,
}

impl JupiterPriceOracle {
    pub fn new() -> Result<Self, KoraError> {
        let api_key = get_jupiter_api_key();
        let custom_url = get_jupiter_api_url_from_env().map_err(|e| {
            log::error!("{e}");
            KoraError::ConfigError(e)
        })?;

        let parsed_url = match custom_url {
            Some(raw_url) => {
                let parsed = parse_jupiter_api_url(&raw_url).map_err(|e| {
                    log::error!("{e}");
                    KoraError::ConfigError(e)
                })?;

                if let Some(warning) = jupiter_api_url_non_https_warning(&parsed, api_key.is_some())
                {
                    log::warn!("{warning}");
                }

                parsed
            }
            None => {
                if api_key.is_none() {
                    log::error!(
                        "Jupiter API key not found. Set JUPITER_API_KEY environment variable (or set JUPITER_API_URL to use a custom endpoint)."
                    );
                    return Err(KoraError::ConfigError(
                        "Jupiter API key not found. Set JUPITER_API_KEY environment variable (or set JUPITER_API_URL to use a custom endpoint)"
                            .to_string(),
                    ));
                }

                parse_jupiter_api_url(JUPITER_API_URL).map_err(KoraError::ConfigError)?
            }
        };

        let api_url = Self::build_price_api_url(&parsed_url);

        Ok(Self { api_url, api_key })
    }

    fn build_price_api_url(base_url: &Url) -> String {
        let trimmed = base_url.as_str().trim_end_matches('/');
        if base_url.path().trim_end_matches('/').ends_with("/price/v3") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/price/v3")
        }
    }

    #[cfg(not(test))]
    pub(crate) fn cache_scope(&self) -> String {
        jupiter_price_cache_scope_for_url(&self.api_url)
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

        self.fetch_prices_from_url(client, &self.api_url, mint_addresses, self.api_key.as_deref())
            .await
    }
}

impl JupiterPriceOracle {
    fn validate_price_data(price_data: &JupiterPriceData, mint: &str) -> Result<(), KoraError> {
        let price = price_data.usd_price;

        math_validator::validate_division(price)?;

        // Sanity check: price should be within reasonable bounds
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

    async fn fetch_prices_from_url(
        &self,
        client: &Client,
        api_url: &str,
        mint_addresses: &[String],
        api_key: Option<&str>,
    ) -> Result<HashMap<String, TokenPrice>, KoraError> {
        if mint_addresses.is_empty() {
            return Ok(HashMap::new());
        }

        let mut all_mints = vec![SOL_MINT.to_string()];
        all_mints.extend_from_slice(mint_addresses);
        let ids = all_mints.join(",");

        let mut request = client.get(api_url).query(&[("ids", &ids)]);
        if let Some(key) = api_key {
            request = request.header(JUPITER_AUTH_HEADER, key);
        }

        let response = request.send().await.map_err(|e| {
            KoraError::RpcError(format!("Jupiter API request failed: {}", sanitize_error!(e)))
        })?;

        if !response.status().is_success() {
            match response.status() {
                StatusCode::TOO_MANY_REQUESTS => {
                    return Err(KoraError::RateLimitExceeded);
                }
                _ => {
                    return Err(KoraError::RpcError(format!(
                        "Jupiter API error: {}",
                        response.status()
                    )));
                }
            }
        }

        let jupiter_response: JupiterResponse = response.json().await.map_err(|e| {
            KoraError::RpcError(format!("Failed to parse Jupiter response: {}", sanitize_error!(e)))
        })?;

        // Get SOL price for conversion
        let sol_price = jupiter_response
            .get(SOL_MINT)
            .ok_or_else(|| KoraError::RpcError("No SOL price data from Jupiter".to_string()))?;

        Self::validate_price_data(sol_price, SOL_MINT)?;

        let mut result = HashMap::new();
        for mint_address in mint_addresses {
            if let Some(price_data) = jupiter_response.get(mint_address.as_str()) {
                Self::validate_price_data(price_data, mint_address)?;

                // Convert f64 USD prices to Decimal at API boundary
                let token_usd =
                    Decimal::from_f64_retain(price_data.usd_price).ok_or_else(|| {
                        KoraError::RpcError(format!("Invalid token price for mint {mint_address}"))
                    })?;
                let sol_usd = Decimal::from_f64_retain(sol_price.usd_price).ok_or_else(|| {
                    KoraError::RpcError("Invalid SOL price from Jupiter".to_string())
                })?;

                let price_in_sol = token_usd / sol_usd;

                result.insert(
                    mint_address.clone(),
                    TokenPrice {
                        price: price_in_sol,
                        confidence: JUPITER_DEFAULT_CONFIDENCE,
                        source: PriceSource::Jupiter,
                        block_id: Some(std::cmp::min(price_data.block_id, sol_price.block_id)),
                    },
                );
            } else {
                log::error!("No price data for mint {mint_address} from Jupiter");
                return Err(KoraError::RpcError(format!(
                    "No price data from Jupiter for mint {mint_address}"
                )));
            }
        }

        if result.is_empty() {
            return Err(KoraError::RpcError("No price data from Jupiter".to_string()));
        }

        Ok(result)
    }
}

#[cfg(test)]
pub(crate) struct JupiterEnvGuard {
    prev_api_key: Option<std::ffi::OsString>,
    prev_api_url: Option<std::ffi::OsString>,
}

#[cfg(test)]
impl JupiterEnvGuard {
    pub(crate) fn clear() -> Self {
        let prev_api_key = std::env::var_os(JUPITER_API_KEY_ENV);
        let prev_api_url = std::env::var_os(JUPITER_API_URL_ENV);
        std::env::remove_var(JUPITER_API_KEY_ENV);
        std::env::remove_var(JUPITER_API_URL_ENV);
        *GLOBAL_JUPITER_API_KEY.write() = None;
        Self { prev_api_key, prev_api_url }
    }
}

#[cfg(test)]
impl Drop for JupiterEnvGuard {
    fn drop(&mut self) {
        *GLOBAL_JUPITER_API_KEY.write() = None;
        match &self.prev_api_key {
            Some(v) => std::env::set_var(JUPITER_API_KEY_ENV, v),
            None => std::env::remove_var(JUPITER_API_KEY_ENV),
        }
        match &self.prev_api_url {
            Some(v) => std::env::set_var(JUPITER_API_URL_ENV, v),
            None => std::env::remove_var(JUPITER_API_URL_ENV),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::{Matcher, Server};
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_new_fails_without_api_key() {
        let _guard = JupiterEnvGuard::clear();

        let result = JupiterPriceOracle::new();
        assert!(result.is_err());
        assert!(matches!(result.err(), Some(KoraError::ConfigError(_))));
    }

    #[test]
    #[serial]
    fn test_new_treats_empty_or_whitespace_env_vars_as_unset() {
        let _guard = JupiterEnvGuard::clear();

        for (url, key) in [
            (None, Some("")),
            (None, Some("   ")),
            (Some(""), None),
            (Some("   "), None),
            (Some(""), Some("")),
        ] {
            match url {
                Some(v) => std::env::set_var(JUPITER_API_URL_ENV, v),
                None => std::env::remove_var(JUPITER_API_URL_ENV),
            }
            match key {
                Some(v) => std::env::set_var(JUPITER_API_KEY_ENV, v),
                None => std::env::remove_var(JUPITER_API_KEY_ENV),
            }

            let result = JupiterPriceOracle::new();
            assert!(
                matches!(result, Err(KoraError::ConfigError(_))),
                "expected ConfigError for url={url:?}, key={key:?}"
            );
        }
    }

    #[test]
    #[serial]
    fn test_new_rejects_invalid_jupiter_api_url() {
        let _guard = JupiterEnvGuard::clear();

        for invalid in [
            "not-a-url",
            "ftp://api.jup.ag",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://localhost@evil.com",
            "https://user:pass@proxy.example.com",
            "https://user@proxy.example.com",
            "https://proxy.example.com?foo=bar",
            "https://proxy.example.com#frag",
        ] {
            std::env::set_var(JUPITER_API_URL_ENV, invalid);
            let err = JupiterPriceOracle::new().err();
            assert!(
                matches!(err, Some(KoraError::ConfigError(ref msg)) if msg.contains(JUPITER_API_URL_ENV)),
                "expected ConfigError for invalid URL '{invalid}', got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn test_new_rejects_non_utf8_jupiter_api_url() {
        use std::os::unix::ffi::OsStringExt;

        let _guard = JupiterEnvGuard::clear();
        std::env::set_var(JUPITER_API_KEY_ENV, "test-api-key");
        std::env::set_var(JUPITER_API_URL_ENV, std::ffi::OsString::from_vec(vec![0xff]));

        let err = JupiterPriceOracle::new().err();
        assert!(
            matches!(err, Some(KoraError::ConfigError(ref msg)) if msg.contains("UTF-8")),
            "expected UTF-8 ConfigError, got {err:?}"
        );
    }

    #[test]
    fn test_build_price_api_url_normalization() {
        for (input, expected) in [
            ("https://api.jup.ag", "https://api.jup.ag/price/v3"),
            ("https://api.jup.ag/", "https://api.jup.ag/price/v3"),
            ("https://proxy.example.com/jup", "https://proxy.example.com/jup/price/v3"),
            ("https://proxy.example.com/jup/", "https://proxy.example.com/jup/price/v3"),
            ("https://proxy.example.com/price/v3", "https://proxy.example.com/price/v3"),
            ("https://proxy.example.com/price/v3/", "https://proxy.example.com/price/v3"),
            ("https://proxy.example.com/jup/price/v3/", "https://proxy.example.com/jup/price/v3"),
            ("http://[::1]:8080/", "http://[::1]:8080/price/v3"),
        ] {
            let parsed = parse_jupiter_api_url(input).expect("URL should parse");
            assert_eq!(JupiterPriceOracle::build_price_api_url(&parsed), expected);
        }
    }

    #[test]
    fn test_jupiter_api_url_non_https_warning() {
        for safe in [
            "https://proxy.example.com",
            "http://localhost:8080",
            "http://LOCALHOST:8080",
            "http://localhost.:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            let parsed = parse_jupiter_api_url(safe).expect("URL should parse");
            assert!(
                jupiter_api_url_non_https_warning(&parsed, true).is_none(),
                "expected no warning for '{safe}'"
            );
        }

        for unsafe_url in [
            "http://proxy.internal:8080",
            "http://localhost.evil.com",
            "http://localhost..:8080",
            "http://127.0.0.1.evil.com",
            "http://10.0.0.5:8080",
        ] {
            let parsed = parse_jupiter_api_url(unsafe_url).expect("URL should parse");
            let warning_with_key = jupiter_api_url_non_https_warning(&parsed, true);
            assert!(
                warning_with_key.as_ref().is_some_and(|w| w.contains(JUPITER_API_KEY_ENV)),
                "expected key-exposure warning for '{unsafe_url}', got {warning_with_key:?}"
            );
            let warning_without_key = jupiter_api_url_non_https_warning(&parsed, false);
            assert!(
                warning_without_key.as_ref().is_some_and(|w| !w.contains(JUPITER_API_KEY_ENV)),
                "expected non-HTTPS warning without key mention for '{unsafe_url}', got {warning_without_key:?}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_custom_url_without_api_key_omits_auth_header() {
        let _guard = JupiterEnvGuard::clear();

        let mock_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9
            }
        }"#;

        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", Matcher::Missing)
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .expect(2)
            .create();

        std::env::set_var(JUPITER_API_URL_ENV, server.url());
        let client = Client::new();

        // Unset JUPITER_API_KEY
        let oracle = JupiterPriceOracle::new().unwrap();
        let price = oracle.get_price(&client, SOL_MINT).await.unwrap();
        assert_eq!(price.price, Decimal::from(1));

        // Empty JUPITER_API_KEY="" must also omit the header rather than sending an empty value
        std::env::set_var(JUPITER_API_KEY_ENV, "");
        let oracle = JupiterPriceOracle::new().unwrap();
        let price = oracle.get_price(&client, SOL_MINT).await.unwrap();
        assert_eq!(price.price, Decimal::from(1));

        mock.assert();
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_custom_url_with_api_key_sends_auth_header() {
        let _guard = JupiterEnvGuard::clear();

        let mock_response = r#"{
            "So11111111111111111111111111111111111111112": {
                "usdPrice": 100.0,
                "blockId": 12345,
                "decimals": 9
            }
        }"#;

        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/price/v3")
            .match_header("x-api-key", "custom-api-key")
            .match_query(Matcher::UrlEncoded("ids".to_string(), format!("{SOL_MINT},{SOL_MINT}")))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_response)
            .expect(1)
            .create();

        std::env::set_var(JUPITER_API_URL_ENV, format!("{}/price/v3/", server.url()));
        std::env::set_var(JUPITER_API_KEY_ENV, "custom-api-key");

        let client = Client::new();
        let oracle = JupiterPriceOracle::new().unwrap();
        let price = oracle.get_price(&client, SOL_MINT).await.unwrap();
        assert_eq!(price.price, Decimal::from(1));

        mock.assert();
    }

    #[tokio::test]
    #[serial]
    async fn test_jupiter_price_fetch_with_api_key() {
        let _guard = JupiterEnvGuard::clear();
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
        let _guard = JupiterEnvGuard::clear();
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
        let _guard = JupiterEnvGuard::clear();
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
        let _guard = JupiterEnvGuard::clear();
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
        let _guard = JupiterEnvGuard::clear();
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
