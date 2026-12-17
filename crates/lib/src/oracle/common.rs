use super::{validate_usd_price, PriceSource, TokenPrice};
use crate::{constant::SOL_MINT, error::KoraError, sanitize_error};
use reqwest::{
    header::{HeaderName, HeaderValue},
    RequestBuilder, StatusCode,
};
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use std::collections::HashMap;

const HTTP_ORACLE_DEFAULT_CONFIDENCE: f64 = 0.95;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 4096;

pub(super) type ApiKeyHeader = (HeaderName, HeaderValue);

#[derive(Debug, Clone, Copy)]
pub(super) struct UsdQuote {
    pub usd: f64,
    pub updated_at: Option<i64>,
    pub block_id: Option<u64>,
}

pub(super) enum FetchError {
    Request(reqwest::Error),
    RateLimited,
    Status { status: StatusCode, detail: Option<String> },
    BodyTooLarge,
    Parse(serde_json::Error),
}

impl FetchError {
    pub(super) fn into_kora_error(self, source: &PriceSource) -> KoraError {
        match self {
            Self::Request(e) => KoraError::RpcError(format!(
                "{source:?} price API request failed: {}",
                sanitize_error!(e.without_url())
            )),
            Self::RateLimited => KoraError::RateLimitExceeded,
            Self::Status { status, detail } => {
                if let Some(detail) = detail {
                    log::error!(
                        "{source:?} price API error: {status}: {}",
                        sanitize_error!(detail)
                    );
                }
                KoraError::RpcError(format!("{source:?} price API error: {status}"))
            }
            Self::BodyTooLarge => {
                KoraError::RpcError(format!("{source:?} price response exceeded maximum size"))
            }
            Self::Parse(e) => KoraError::RpcError(format!(
                "Failed to parse {source:?} price response: {}",
                sanitize_error!(e)
            )),
        }
    }
}

pub(super) fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

pub(super) fn parse_auth(header: &str, key: String) -> Result<ApiKeyHeader, KoraError> {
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

pub(super) fn mints_with_sol_first(mint_addresses: &[String]) -> Vec<&str> {
    let mut mints = vec![SOL_MINT];
    for mint in mint_addresses {
        if !mints.contains(&mint.as_str()) {
            mints.push(mint);
        }
    }
    mints
}

async fn read_capped_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, FetchError> {
    if response.content_length().is_some_and(|len| len > max_bytes as u64) {
        return Err(FetchError::BodyTooLarge);
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(FetchError::Request)? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(FetchError::BodyTooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(super) async fn fetch_json<T: DeserializeOwned>(
    request: RequestBuilder,
    error_detail: Option<fn(&str) -> Option<String>>,
) -> Result<T, FetchError> {
    let response = request.send().await.map_err(FetchError::Request)?;

    match response.status() {
        status if status.is_success() => {}
        StatusCode::TOO_MANY_REQUESTS => return Err(FetchError::RateLimited),
        status => {
            let detail = match error_detail {
                Some(error_detail) => read_capped_body(response, MAX_ERROR_BODY_BYTES)
                    .await
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .and_then(|body| error_detail(&body)),
                None => None,
            };
            return Err(FetchError::Status { status, detail });
        }
    }

    let bytes = read_capped_body(response, MAX_RESPONSE_BYTES).await?;
    serde_json::from_slice(&bytes).map_err(FetchError::Parse)
}

pub(super) fn to_sol_prices(
    source: PriceSource,
    mint_addresses: &[String],
    usd_quotes: &HashMap<&str, UsdQuote>,
) -> Result<HashMap<String, TokenPrice>, KoraError> {
    let sol = *usd_quotes
        .get(SOL_MINT)
        .ok_or_else(|| KoraError::RpcError(format!("No SOL price data from {source:?}")))?;
    validate_usd_price(sol.usd, SOL_MINT)?;
    let sol_usd = Decimal::from_f64_retain(sol.usd)
        .ok_or_else(|| KoraError::RpcError(format!("Invalid SOL price from {source:?}")))?;

    mint_addresses
        .iter()
        .map(|mint| {
            let token = *usd_quotes.get(mint.as_str()).ok_or_else(|| {
                log::error!("No price data for mint {mint} from {source:?}");
                KoraError::RpcError(format!("No price data from {source:?} for mint {mint}"))
            })?;
            validate_usd_price(token.usd, mint)?;
            let token_usd = Decimal::from_f64_retain(token.usd).ok_or_else(|| {
                KoraError::RpcError(format!("Invalid token price for mint {mint}"))
            })?;
            Ok((
                mint.clone(),
                TokenPrice {
                    price: token_usd / sol_usd,
                    confidence: HTTP_ORACLE_DEFAULT_CONFIDENCE,
                    source: source.clone(),
                    block_id: token.block_id.min(sol.block_id),
                    updated_at: token.updated_at.min(sol.updated_at),
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Server;
    use reqwest::Client;
    use serde_json::Value;

    #[tokio::test]
    async fn test_fetch_json_rejects_oversized_response() {
        let mut server = Server::new_async().await;
        let oversized = format!(r#"{{"pad":"{}"}}"#, "a".repeat(MAX_RESPONSE_BYTES));
        let _mock = server.mock("GET", "/big").with_body(oversized).create_async().await;

        let err = fetch_json::<Value>(Client::new().get(format!("{}/big", server.url())), None)
            .await
            .err()
            .unwrap()
            .into_kora_error(&PriceSource::Custom);

        assert_eq!(
            err,
            KoraError::RpcError("Custom price response exceeded maximum size".to_string())
        );
    }

    #[tokio::test]
    async fn test_fetch_json_preserves_status_on_oversized_error_body() {
        let mut server = Server::new_async().await;
        let oversized = "x".repeat(MAX_ERROR_BODY_BYTES + 1);
        let _mock =
            server.mock("GET", "/err").with_status(502).with_body(oversized).create_async().await;

        let err = fetch_json::<Value>(
            Client::new().get(format!("{}/err", server.url())),
            Some(|body| Some(body.to_string())),
        )
        .await
        .err()
        .unwrap();

        assert!(matches!(
            err,
            FetchError::Status { status: StatusCode::BAD_GATEWAY, detail: None }
        ));
    }
}
