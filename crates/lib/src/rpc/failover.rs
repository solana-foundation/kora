use crate::{
    config::RpcFailoverConfig, error::KoraError, metrics::RpcFailoverMetrics, sanitize_error,
    transaction::TransactionUtil,
};
use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::Mutex;
use prometheus::{Counter, Gauge};
use serde_json::Value;
use solana_client::{
    client_error::{
        reqwest::{
            self,
            header::{CONTENT_TYPE, RETRY_AFTER},
            StatusCode, Url,
        },
        ClientError, ClientErrorKind, Result as ClientResult,
    },
    rpc_custom_error::{
        NodeUnhealthyErrorData, JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
        JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE,
    },
    rpc_request::{RpcError, RpcRequest, RpcResponseErrorData},
    rpc_response::RpcSimulateTransactionResult,
    rpc_sender::{RpcSender, RpcTransportStats},
};
use solana_rpc_client::{api::error_object::RpcErrorObject, http_sender::HttpSender};
use solana_sdk::transaction::TransactionError;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::watch, time::Instant};

const JSON_RPC_INTERNAL_ERROR: i64 = -32603;

const ENDPOINT_FAULT_CODES: [i64; 2] =
    [JSON_RPC_INTERNAL_ERROR, JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY];

const ENDPOINT_FAULT_CLIENT_STATUSES: [StatusCode; 5] = [
    StatusCode::UNAUTHORIZED,
    StatusCode::PAYMENT_REQUIRED,
    StatusCode::FORBIDDEN,
    StatusCode::NOT_FOUND,
    StatusCode::REQUEST_TIMEOUT,
];

const RATE_LIMIT_RETRIES: u32 = 5;
const DEFAULT_RATE_LIMIT_PAUSE: Duration = Duration::from_millis(500);
const MAX_RETRY_AFTER_SECONDS: u64 = 120;

const FALLBACK_HORIZON: Duration = Duration::from_secs(u32::MAX as u64);

#[derive(Clone, Copy, Debug)]
pub struct FailoverPolicy {
    pub attempt_timeout: Duration,
    pub request_timeout: Duration,
    pub failure_threshold: u32,
    pub cooldown: Duration,
}

impl From<&RpcFailoverConfig> for FailoverPolicy {
    fn from(config: &RpcFailoverConfig) -> Self {
        Self {
            attempt_timeout: Duration::from_secs(config.attempt_timeout_seconds),
            request_timeout: Duration::from_secs(config.request_timeout_seconds),
            failure_threshold: config.failure_threshold,
            cooldown: Duration::from_secs(config.cooldown_seconds),
        }
    }
}

fn after(now: Instant, duration: Duration) -> Instant {
    now.checked_add(duration).unwrap_or_else(|| now + FALLBACK_HORIZON)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BreakerState {
    Closed,
    Open { until: Instant },
    HalfOpen,
}

#[derive(Clone, Copy, Debug)]
struct Admission {
    generation: u64,
    probe: bool,
}

#[derive(Debug)]
struct Breaker {
    state: BreakerState,
    consecutive_failures: u32,
    generation: u64,
    circuit_open: Gauge,
}

impl Breaker {
    fn new(circuit_open: Gauge) -> Self {
        circuit_open.set(0.0);
        Self { state: BreakerState::Closed, consecutive_failures: 0, generation: 0, circuit_open }
    }

    fn is_open(&self) -> bool {
        self.state != BreakerState::Closed
    }

    fn admission(&self, probe: bool) -> Admission {
        Admission { generation: self.generation, probe }
    }

    fn transition(&mut self, state: BreakerState) {
        self.state = state;
        self.generation += 1;
        self.circuit_open.set(if self.is_open() { 1.0 } else { 0.0 });
    }

    fn open(&mut self, now: Instant, policy: &FailoverPolicy) {
        self.transition(BreakerState::Open { until: after(now, policy.cooldown) });
    }

    fn admit(&mut self, now: Instant) -> Option<Admission> {
        match self.state {
            BreakerState::Closed => Some(self.admission(false)),
            BreakerState::Open { until } if now >= until => {
                self.transition(BreakerState::HalfOpen);
                Some(self.admission(true))
            }
            BreakerState::Open { .. } | BreakerState::HalfOpen => None,
        }
    }

    fn would_admit(&self, now: Instant) -> bool {
        match self.state {
            BreakerState::Closed => true,
            BreakerState::Open { until } => now >= until,
            BreakerState::HalfOpen => false,
        }
    }

    fn record_success(&mut self, admission: Admission) {
        if admission.generation != self.generation {
            return;
        }
        if self.is_open() {
            self.transition(BreakerState::Closed);
        }
        self.consecutive_failures = 0;
    }

    fn record_failure(&mut self, admission: Admission, now: Instant, policy: &FailoverPolicy) {
        if admission.generation != self.generation {
            return;
        }
        match self.state {
            BreakerState::Closed => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= policy.failure_threshold {
                    self.open(now, policy);
                }
            }
            BreakerState::HalfOpen if admission.probe => self.open(now, policy),
            BreakerState::HalfOpen | BreakerState::Open { .. } => {}
        }
    }
}

struct WssEndpoint {
    url: Url,
    redacted_url: String,
}

struct Endpoint {
    index: usize,
    url: Url,
    wss: Option<WssEndpoint>,
    label: String,
    redacted_url: String,
    failovers: Counter,
    breaker: Mutex<Breaker>,
}

fn parse_endpoint_url(
    raw: &str,
    allowed_schemes: &[&str],
    invalid: impl Fn() -> KoraError,
) -> Result<(Url, String), KoraError> {
    let url = Url::parse(raw).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(&invalid)?;
    if !allowed_schemes.contains(&url.scheme()) {
        return Err(invalid());
    }
    let redacted = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    Ok((url, redacted))
}

fn parse_wss_url(index: usize, raw: &str) -> Result<WssEndpoint, KoraError> {
    let invalid =
        || KoraError::ConfigError(format!("Solana WSS URL #{index} is not a valid ws or wss URL"));
    let (url, redacted_url) = parse_endpoint_url(raw, &["ws", "wss"], invalid)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(KoraError::ConfigError(format!(
            "Solana WSS URL #{index} must not contain embedded userinfo credentials"
        )));
    }
    Ok(WssEndpoint { url, redacted_url })
}

impl Endpoint {
    fn parse(index: usize, raw: &str, raw_wss: Option<&str>) -> Result<Self, KoraError> {
        let invalid = || {
            KoraError::ConfigError(format!(
                "Solana RPC URL #{index} is not a valid http or https URL"
            ))
        };
        let (url, redacted_url) = parse_endpoint_url(raw, &["http", "https"], invalid)?;
        let wss = raw_wss.map(|raw_wss| parse_wss_url(index, raw_wss)).transpose()?;
        let (failovers, circuit_open) = RpcFailoverMetrics::endpoint(index);
        Ok(Self {
            index,
            label: format!("Solana RPC endpoint #{index} ({redacted_url})"),
            redacted_url,
            url,
            wss,
            failovers,
            breaker: Mutex::new(Breaker::new(circuit_open)),
        })
    }

    fn begin<'a>(&'a self, forced: bool, policy: &'a FailoverPolicy) -> Option<Attempt<'a>> {
        let mut breaker = self.breaker.lock();
        let admission =
            if forced { Some(breaker.admission(false)) } else { breaker.admit(Instant::now()) };
        admission.map(|admission| Attempt { endpoint: self, policy, admission, settled: false })
    }

    fn fault_message(&self, error: &ClientError) -> String {
        format!("{} failed: {}", self.label, sanitize_error!(error))
    }
}

struct Attempt<'a> {
    endpoint: &'a Endpoint,
    policy: &'a FailoverPolicy,
    admission: Admission,
    settled: bool,
}

impl Attempt<'_> {
    fn succeed(mut self) {
        self.settled = true;
        self.endpoint.breaker.lock().record_success(self.admission);
    }

    fn fail(mut self) {
        self.settled = true;
        self.endpoint.breaker.lock().record_failure(self.admission, Instant::now(), self.policy);
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if !self.settled && self.admission.probe {
            self.endpoint.breaker.lock().record_failure(
                self.admission,
                Instant::now(),
                self.policy,
            );
        }
    }
}

enum Outcome {
    Answered(ClientResult<Value>),
    Rejected(ClientError),
    EndpointFault(ClientError),
    RateLimited { error: ClientError, retry_after: Duration },
}

fn malformed(message: &str) -> Outcome {
    Outcome::EndpointFault(RpcError::RpcRequestError(message.to_string()).into())
}

pub struct FailoverSender {
    client: reqwest::Client,
    endpoints: Vec<Endpoint>,
    policy: FailoverPolicy,
    request_id: AtomicU64,
    stats: Mutex<RpcTransportStats>,
    active_endpoint: watch::Sender<usize>,
}

impl FailoverSender {
    #[cfg(test)]
    pub fn new(urls: &[String], policy: FailoverPolicy) -> Result<Self, KoraError> {
        Self::new_with_wss(urls, &[], policy)
    }

    pub fn new_with_wss(
        urls: &[String],
        wss_urls: &[String],
        policy: FailoverPolicy,
    ) -> Result<Self, KoraError> {
        let has_wss = wss_urls.iter().any(|url| !url.trim().is_empty());
        if has_wss && wss_urls.len() > urls.len() {
            return Err(KoraError::ConfigError(format!(
                "More Solana WSS URLs ({}) than RPC URLs ({}) were provided",
                wss_urls.len(),
                urls.len()
            )));
        }

        let mut unique: Vec<(&str, Option<&str>)> = Vec::new();
        for (raw_idx, raw_rpc) in urls.iter().enumerate() {
            let rpc = raw_rpc.trim();
            let wss = if has_wss {
                wss_urls.get(raw_idx).map(|u| u.trim()).filter(|u| !u.is_empty())
            } else {
                None
            };
            if rpc.is_empty() {
                if wss.is_some() {
                    return Err(KoraError::ConfigError(format!(
                        "Solana WSS URL #{raw_idx} has no corresponding RPC URL"
                    )));
                }
                continue;
            }
            if let Some(raw_wss) = wss {
                // Validate every configured WSS URL even if the RPC entry is a duplicate.
                parse_wss_url(raw_idx, raw_wss)?;
            }
            if let Some((_, existing_wss)) =
                unique.iter_mut().find(|(existing_rpc, _)| *existing_rpc == rpc)
            {
                if existing_wss.is_none() && wss.is_some() {
                    *existing_wss = wss;
                }
            } else {
                unique.push((rpc, wss));
            }
        }
        if unique.is_empty() {
            return Err(KoraError::ConfigError("No Solana RPC URL was given".to_string()));
        }
        let endpoints = unique
            .into_iter()
            .enumerate()
            .map(|(index, (url, wss))| Endpoint::parse(index, url, wss))
            .collect::<Result<Vec<_>, _>>()?;
        let client = reqwest::Client::builder()
            .default_headers(HttpSender::default_headers())
            .pool_idle_timeout(policy.request_timeout)
            .build()
            .map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Failed to build the Solana RPC HTTP client: {}",
                    sanitize_error!(e)
                ))
            })?;
        let (active_endpoint, _) = watch::channel(0);
        Ok(Self {
            client,
            endpoints,
            policy,
            request_id: AtomicU64::new(0),
            stats: Mutex::new(RpcTransportStats::default()),
            active_endpoint,
        })
    }

    pub fn active_endpoint_index(&self) -> usize {
        *self.active_endpoint.borrow()
    }

    pub fn subscribe_active_endpoint(&self) -> watch::Receiver<usize> {
        self.active_endpoint.subscribe()
    }

    pub fn wss_url_for(&self, index: usize) -> Option<&Url> {
        self.endpoints.get(index).and_then(|endpoint| endpoint.wss.as_ref().map(|w| &w.url))
    }

    pub fn redacted_wss_url_for(&self, index: usize) -> Option<&str> {
        self.endpoints
            .get(index)
            .and_then(|endpoint| endpoint.wss.as_ref().map(|w| w.redacted_url.as_str()))
    }

    pub fn has_any_wss(&self) -> bool {
        self.endpoints.iter().any(|endpoint| endpoint.wss.is_some())
    }

    pub fn endpoints_missing_wss(&self) -> Vec<&str> {
        self.endpoints
            .iter()
            .filter(|endpoint| endpoint.wss.is_none())
            .map(|endpoint| endpoint.label.as_str())
            .collect()
    }

    fn sync_active_endpoint(&self) {
        // Compute active endpoint inside `send_if_modified` so breaker reads and watch
        // publication are serialized and concurrent calls cannot overwrite with stale indices.
        self.active_endpoint.send_if_modified(|current| {
            let next = self
                .endpoints
                .iter()
                .find(|endpoint| !endpoint.breaker.lock().is_open())
                .map(|endpoint| endpoint.index)
                .unwrap_or(*current);
            if *current != next {
                *current = next;
                true
            } else {
                false
            }
        });
    }

    async fn dispatch(
        &self,
        sent_transaction: Option<&Value>,
        body: Bytes,
        started: Instant,
    ) -> ClientResult<Value> {
        let deadline = after(started, self.policy.request_timeout);
        let mut last_fault: Option<(usize, ClientError)> = None;
        let mut attempted = false;

        'passes: for forced in [false, true] {
            if forced && attempted {
                break;
            }
            for endpoint in &self.endpoints {
                if deadline.saturating_duration_since(Instant::now()).is_zero() {
                    break 'passes;
                }
                let Some(attempt) = endpoint.begin(forced, &self.policy) else {
                    continue;
                };
                attempted = true;
                if let Some((failed_index, _)) = &last_fault {
                    self.endpoints[*failed_index].failovers.inc();
                }
                match self.attempt(endpoint, forced, &body, deadline).await {
                    Outcome::Answered(Err(error))
                        if last_fault.is_some()
                            && error.get_transaction_error()
                                == Some(TransactionError::AlreadyProcessed) =>
                    {
                        attempt.succeed();
                        self.sync_active_endpoint();
                        return match sent_transaction.and_then(sent_transaction_signature) {
                            Some(signature) => Ok(signature),
                            None => Err(error),
                        };
                    }
                    Outcome::Answered(result) => {
                        attempt.succeed();
                        self.sync_active_endpoint();
                        return result;
                    }
                    Outcome::Rejected(error) => {
                        drop(attempt);
                        self.sync_active_endpoint();
                        return Err(error);
                    }
                    Outcome::EndpointFault(error) | Outcome::RateLimited { error, .. } => {
                        attempt.fail();
                        self.sync_active_endpoint();
                        log::warn!("{}", endpoint.fault_message(&error));
                        last_fault = Some((endpoint.index, error));
                    }
                }
            }
        }

        Err(match last_fault {
            Some((_, error)) => error,
            None => RpcError::RpcRequestError(
                "Solana RPC request timed out before any endpoint was tried".to_string(),
            )
            .into(),
        })
    }

    async fn attempt(
        &self,
        endpoint: &Endpoint,
        forced: bool,
        body: &Bytes,
        deadline: Instant,
    ) -> Outcome {
        let mut rate_limit_retries = RATE_LIMIT_RETRIES;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = if self.endpoints.len() == 1 {
                remaining
            } else {
                remaining.min(self.policy.attempt_timeout)
            };
            match self.call(&endpoint.url, body.clone(), timeout).await {
                Outcome::RateLimited { retry_after, .. }
                    if rate_limit_retries > 0
                        && Instant::now() + retry_after < deadline
                        && !self.has_fallback_after(endpoint.index, forced) =>
                {
                    rate_limit_retries -= 1;
                    tokio::time::sleep(retry_after).await;
                }
                outcome => return outcome,
            }
        }
    }

    fn has_fallback_after(&self, index: usize, forced: bool) -> bool {
        let now = Instant::now();
        self.endpoints[index + 1..]
            .iter()
            .any(|endpoint| forced || endpoint.breaker.lock().would_admit(now))
    }

    async fn call(&self, url: &Url, body: Bytes, timeout: Duration) -> Outcome {
        let response = match self
            .client
            .post(url.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(timeout)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => return Outcome::EndpointFault(e.without_url().into()),
        };
        if let Err(e) = response.error_for_status_ref() {
            let error = e.without_url().into();
            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_after = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|seconds| *seconds < MAX_RETRY_AFTER_SECONDS)
                    .map_or(DEFAULT_RATE_LIMIT_PAUSE, Duration::from_secs);
                return Outcome::RateLimited { error, retry_after };
            }
            if status.is_server_error() || ENDPOINT_FAULT_CLIENT_STATUSES.contains(&status) {
                return Outcome::EndpointFault(error);
            }
            return Outcome::Rejected(error);
        }
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(e) => return Outcome::EndpointFault(e.without_url().into()),
        };
        let mut json = match serde_json::from_slice::<Value>(&bytes) {
            Ok(json) => json,
            Err(e) => return Outcome::EndpointFault(ClientErrorKind::SerdeJson(e).into()),
        };
        let Some(object) = json.as_object_mut() else {
            return Outcome::EndpointFault(
                RpcError::RpcRequestError(format!(
                    "RPC response is not a JSON object: {}",
                    sanitize_error!(json)
                ))
                .into(),
            );
        };
        match object.remove("error") {
            Some(error @ Value::Object(_)) => return classify_error_object(error),
            Some(Value::Null) | None => {}
            Some(_) => return malformed("RPC response has an error that is not an object"),
        }
        match object.remove("result") {
            Some(result) => Outcome::Answered(Ok(result)),
            None => malformed("RPC response has neither a result nor an error"),
        }
    }
}

fn sent_transaction_signature(params: &Value) -> Option<Value> {
    let encoding = params.get(1).and_then(|config| config.get("encoding"));
    if encoding.and_then(Value::as_str) != Some("base64") {
        return None;
    }
    let encoded = params.get(0)?.as_str()?;
    let transaction = TransactionUtil::decode_b64_transaction(encoded).ok()?;
    transaction.signatures.first().map(|signature| Value::String(signature.to_string()))
}

fn classify_error_object(error: Value) -> Outcome {
    let object = match serde_json::from_value::<RpcErrorObject>(error.clone()) {
        Ok(object) => object,
        Err(e) => {
            return Outcome::EndpointFault(
                RpcError::RpcRequestError(format!(
                    "Failed to deserialize RPC error response: {}",
                    sanitize_error!(format!("{error} [{e}]"))
                ))
                .into(),
            )
        }
    };
    let data = match object.code {
        JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE => {
            serde_json::from_value::<RpcSimulateTransactionResult>(error["data"].clone())
                .map(RpcResponseErrorData::SendTransactionPreflightFailure)
                .unwrap_or(RpcResponseErrorData::Empty)
        }
        JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY => {
            serde_json::from_value::<NodeUnhealthyErrorData>(error["data"].clone())
                .map(|data| RpcResponseErrorData::NodeUnhealthy {
                    num_slots_behind: data.num_slots_behind,
                })
                .unwrap_or(RpcResponseErrorData::Empty)
        }
        _ => RpcResponseErrorData::Empty,
    };
    let endpoint_fault = ENDPOINT_FAULT_CODES.contains(&object.code);
    let error: ClientError =
        RpcError::RpcResponseError { code: object.code, message: object.message, data }.into();
    if endpoint_fault {
        Outcome::EndpointFault(error)
    } else {
        Outcome::Answered(Err(error))
    }
}

#[async_trait]
impl RpcSender for FailoverSender {
    async fn send(&self, request: RpcRequest, params: Value) -> ClientResult<Value> {
        let started = Instant::now();
        let request_id = self.request_id.fetch_add(1, Ordering::Relaxed);
        let sent_transaction = (request == RpcRequest::SendTransaction).then(|| params.clone());
        let body = Bytes::from(request.build_request_json(request_id, params).to_string());
        let result = self.dispatch(sent_transaction.as_ref(), body, started).await;
        let mut stats = self.stats.lock();
        stats.request_count += 1;
        stats.elapsed_time += started.elapsed();
        result
    }

    fn get_transport_stats(&self) -> RpcTransportStats {
        self.stats.lock().clone()
    }

    fn url(&self) -> String {
        self.endpoints
            .iter()
            .map(|endpoint| endpoint.redacted_url.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Thin `RpcSender` wrapper so `RpcClient` and `WsConfirmationClient` share the same
/// `Arc<FailoverSender>` without duplicating endpoint lists or failover state.
pub struct SharedFailoverSender(pub Arc<FailoverSender>);

#[async_trait]
impl RpcSender for SharedFailoverSender {
    async fn send(&self, request: RpcRequest, params: Value) -> ClientResult<Value> {
        self.0.send(request, params).await
    }

    fn get_transport_stats(&self) -> RpcTransportStats {
        self.0.get_transport_stats()
    }

    fn url(&self) -> String {
        self.0.url()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use mockito::{Mock, Server, ServerGuard};
    use serde_json::json;
    use solana_sdk::{
        hash::Hash,
        signature::Keypair,
        signer::Signer,
        transaction::{Transaction, TransactionError},
    };
    use solana_system_interface::instruction::transfer;
    use std::sync::{atomic::AtomicUsize, Arc};

    fn policy(
        attempt_ms: u64,
        request_ms: u64,
        failure_threshold: u32,
        cooldown_ms: u64,
    ) -> FailoverPolicy {
        FailoverPolicy {
            attempt_timeout: Duration::from_millis(attempt_ms),
            request_timeout: Duration::from_millis(request_ms),
            failure_threshold,
            cooldown: Duration::from_millis(cooldown_ms),
        }
    }

    fn fast_policy() -> FailoverPolicy {
        policy(300, 5_000, 3, 30_000)
    }

    fn sender(urls: &[&str], policy: FailoverPolicy) -> FailoverSender {
        let urls: Vec<String> = urls.iter().map(|url| url.to_string()).collect();
        FailoverSender::new(&urls, policy).unwrap()
    }

    fn expire_cooldown(sender: &FailoverSender, index: usize) {
        let mut breaker = sender.endpoints[index].breaker.lock();
        assert!(matches!(breaker.state, BreakerState::Open { .. }));
        breaker.state = BreakerState::Open { until: Instant::now() };
    }

    fn test_breaker() -> Breaker {
        Breaker::new(Gauge::new("test_rpc_endpoint_circuit_open", "test").unwrap())
    }

    fn signed_transaction() -> (String, String) {
        let payer = Keypair::new();
        let transaction = Transaction::new_signed_with_payer(
            &[transfer(&payer.pubkey(), &Keypair::new().pubkey(), 1)],
            Some(&payer.pubkey()),
            &[&payer],
            Hash::default(),
        );
        let encoded = STANDARD.encode(bincode::serialize(&transaction).unwrap());
        (encoded, transaction.signatures[0].to_string())
    }

    async fn mock_already_processed(server: &mut ServerGuard) -> Mock {
        mock_rpc_error(
            server,
            json!({
                "code": JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE,
                "message": "Transaction simulation failed: This transaction has already been processed",
                "data": {"err": "AlreadyProcessed", "logs": []}
            }),
        )
        .await
    }

    async fn hanging_endpoint() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                held.push(socket);
            }
        });
        (url, accepted)
    }

    async fn mock_result(server: &mut ServerGuard, result: Value) -> Mock {
        server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "id": 0, "result": result}).to_string())
            .create_async()
            .await
    }

    async fn mock_rpc_error(server: &mut ServerGuard, error: Value) -> Mock {
        server
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "id": 0, "error": error}).to_string())
            .create_async()
            .await
    }

    async fn mock_status(server: &mut ServerGuard, status: usize, body: &str) -> Mock {
        server.mock("POST", "/").with_status(status).with_body(body).create_async().await
    }

    async fn get_slot(sender: &FailoverSender) -> ClientResult<Value> {
        sender.send(RpcRequest::GetSlot, Value::Null).await
    }

    #[tokio::test]
    async fn test_silent_primary_times_out_per_attempt_and_secondary_answers() {
        let (primary, accepted) = hanging_endpoint().await;
        let mut secondary = Server::new_async().await;
        let answer = mock_result(&mut secondary, json!(42)).await;
        let sender = sender(&[&primary, &secondary.url()], policy(200, 10_000, 3, 30_000));

        let started = std::time::Instant::now();
        assert_eq!(get_slot(&sender).await.unwrap(), json!(42));

        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        answer.assert_async().await;
    }

    #[tokio::test]
    async fn test_rate_limited_primary_fails_over_without_retrying() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let limited = primary
            .mock("POST", "/")
            .with_status(429)
            .with_header("retry-after", "5")
            .expect(1)
            .create_async()
            .await;
        let answer = mock_result(&mut secondary, json!(7)).await;
        let sender = sender(&[&primary.url(), &secondary.url()], fast_policy());

        let started = std::time::Instant::now();
        assert_eq!(get_slot(&sender).await.unwrap(), json!(7));

        assert!(started.elapsed() < Duration::from_secs(2));
        limited.assert_async().await;
        answer.assert_async().await;
    }

    #[tokio::test]
    async fn test_rate_limited_single_endpoint_is_retried_after_retry_after() {
        let mut only = Server::new_async().await;
        let limited = only
            .mock("POST", "/")
            .with_status(429)
            .with_header("retry-after", "1")
            .expect(1)
            .create_async()
            .await;
        let answer = mock_result(&mut only, json!(11)).await.expect(1);
        let sender = sender(&[&only.url()], fast_policy());

        let started = std::time::Instant::now();
        assert_eq!(get_slot(&sender).await.unwrap(), json!(11));

        assert!(
            started.elapsed() >= Duration::from_secs(1),
            "retried after {:?}",
            started.elapsed()
        );
        limited.assert_async().await;
        answer.assert_async().await;
        assert!(!sender.endpoints[0].breaker.lock().is_open());
    }

    #[tokio::test]
    async fn test_rate_limited_last_remaining_endpoint_is_retried() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let failing = mock_status(&mut primary, 500, "down").await.expect(1);
        let limited = secondary.mock("POST", "/").with_status(429).expect(1).create_async().await;
        let answer = mock_result(&mut secondary, json!(12)).await.expect(1);
        let sender = sender(&[&primary.url(), &secondary.url()], fast_policy());

        assert_eq!(get_slot(&sender).await.unwrap(), json!(12));

        failing.assert_async().await;
        limited.assert_async().await;
        answer.assert_async().await;
    }

    #[tokio::test]
    async fn test_rate_limit_retries_stop_at_the_request_deadline() {
        let mut only = Server::new_async().await;
        let limited = only
            .mock("POST", "/")
            .with_status(429)
            .with_header("retry-after", "5")
            .expect(1)
            .create_async()
            .await;
        let sender = sender(&[&only.url()], policy(300, 2_000, 3, 30_000));

        let started = std::time::Instant::now();
        let error = get_slot(&sender).await.unwrap_err();

        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(
            error.kind(),
            ClientErrorKind::Reqwest(e) if e.status() == Some(StatusCode::TOO_MANY_REQUESTS)
        ));
        limited.assert_async().await;
    }

    #[tokio::test]
    async fn test_endpoint_faults_fail_over_and_count_on_the_breaker() {
        let rpc_error =
            |code: i64| json!({"jsonrpc": "2.0", "id": 0, "error": {"code": code, "message": "x"}});
        for (status, body) in [
            (200, rpc_error(JSON_RPC_INTERNAL_ERROR).to_string()),
            (200, "<html>maintenance</html>".to_string()),
            (200, "[1,2]".to_string()),
            (200, json!({"jsonrpc": "2.0", "id": 0}).to_string()),
            (200, json!({"jsonrpc": "2.0", "id": 0, "error": "boom"}).to_string()),
            (401, "bad key".to_string()),
            (402, "quota exhausted".to_string()),
            (403, "bad key".to_string()),
            (404, "not found".to_string()),
            (500, "oops".to_string()),
            (503, "down".to_string()),
        ] {
            let mut primary = Server::new_async().await;
            let mut secondary = Server::new_async().await;
            let broken = mock_status(&mut primary, status, &body).await.expect(1);
            let answer = mock_result(&mut secondary, json!(1)).await;
            let sender = sender(&[&primary.url(), &secondary.url()], policy(300, 5_000, 1, 30_000));

            assert_eq!(get_slot(&sender).await.unwrap(), json!(1), "status {status} body {body}");
            assert!(sender.endpoints[0].breaker.lock().is_open(), "status {status} body {body}");
            broken.assert_async().await;
            answer.assert_async().await;
        }
    }

    #[tokio::test]
    async fn test_node_unhealthy_fails_over_and_keeps_error_shape_when_last() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let unhealthy = json!({
            "code": JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
            "message": "Node is behind by 42 slots",
            "data": {"numSlotsBehind": 42}
        });
        mock_rpc_error(&mut primary, unhealthy.clone()).await;
        let answer = mock_result(&mut secondary, json!(3)).await;
        let failover = sender(&[&primary.url(), &secondary.url()], fast_policy());
        assert_eq!(get_slot(&failover).await.unwrap(), json!(3));
        answer.assert_async().await;

        let only = sender(&[&primary.url()], fast_policy());
        let error = get_slot(&only).await.unwrap_err();
        assert!(matches!(
            error.kind(),
            ClientErrorKind::RpcError(RpcError::RpcResponseError {
                code: JSON_RPC_SERVER_ERROR_NODE_UNHEALTHY,
                data: RpcResponseErrorData::NodeUnhealthy { num_slots_behind: Some(42) },
                ..
            })
        ));
    }

    #[tokio::test]
    async fn test_preflight_failure_is_returned_without_failover_or_breaker_failure() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let preflight = mock_rpc_error(
            &mut primary,
            json!({
                "code": JSON_RPC_SERVER_ERROR_SEND_TRANSACTION_PREFLIGHT_FAILURE,
                "message": "Transaction simulation failed",
                "data": {"err": "AccountNotFound", "logs": []}
            }),
        )
        .await
        .expect(3);
        let unused = mock_result(&mut secondary, json!("unused")).await.expect(0);
        let sender = sender(&[&primary.url(), &secondary.url()], policy(300, 5_000, 1, 30_000));

        for _ in 0..3 {
            let error = sender.send(RpcRequest::SendTransaction, json!(["tx"])).await.unwrap_err();
            assert!(matches!(
                error.kind(),
                ClientErrorKind::RpcError(RpcError::RpcResponseError {
                    data: RpcResponseErrorData::SendTransactionPreflightFailure(_),
                    ..
                })
            ));
            assert_eq!(error.get_transaction_error(), Some(TransactionError::AccountNotFound));
        }

        assert!(!sender.endpoints[0].breaker.lock().is_open());
        preflight.assert_async().await;
        unused.assert_async().await;
    }

    #[tokio::test]
    async fn test_breaker_skips_failing_primary_until_cooldown_then_probes_it() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let failing = mock_status(&mut primary, 503, "down").await.expect(2);
        mock_result(&mut secondary, json!(9)).await;
        let sender = sender(&[&primary.url(), &secondary.url()], policy(300, 5_000, 2, 60_000));

        for _ in 0..4 {
            assert_eq!(get_slot(&sender).await.unwrap(), json!(9));
        }
        failing.assert_async().await;
        assert!(sender.endpoints[0].breaker.lock().is_open());

        failing.remove_async().await;
        let recovered = mock_result(&mut primary, json!(1)).await.expect(2);
        expire_cooldown(&sender, 0);

        assert_eq!(get_slot(&sender).await.unwrap(), json!(1));
        assert!(!sender.endpoints[0].breaker.lock().is_open());
        assert_eq!(get_slot(&sender).await.unwrap(), json!(1));
        recovered.assert_async().await;
    }

    #[tokio::test]
    async fn test_failed_probe_reopens_breaker_for_a_full_cooldown() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let failing = mock_status(&mut primary, 500, "down").await.expect(2);
        mock_result(&mut secondary, json!(9)).await;
        let sender = sender(&[&primary.url(), &secondary.url()], policy(300, 5_000, 1, 60_000));

        get_slot(&sender).await.unwrap();
        expire_cooldown(&sender, 0);
        get_slot(&sender).await.unwrap();
        get_slot(&sender).await.unwrap();

        failing.assert_async().await;
        let state = sender.endpoints[0].breaker.lock().state;
        assert!(
            matches!(state, BreakerState::Open { until } if until > Instant::now() + Duration::from_secs(50))
        );
    }

    #[tokio::test]
    async fn test_single_endpoint_is_still_tried_while_its_breaker_is_open() {
        let mut primary = Server::new_async().await;
        let failing = mock_status(&mut primary, 500, "down").await.expect(3);
        let sender = sender(&[&primary.url()], policy(300, 5_000, 1, 60_000));

        for _ in 0..3 {
            assert!(get_slot(&sender).await.is_err());
        }
        failing.assert_async().await;
        assert!(sender.endpoints[0].breaker.lock().is_open());

        failing.remove_async().await;
        mock_result(&mut primary, json!(5)).await;
        assert_eq!(get_slot(&sender).await.unwrap(), json!(5));
        assert!(!sender.endpoints[0].breaker.lock().is_open());
    }

    #[tokio::test]
    async fn test_overall_deadline_caps_attempts_across_endpoints() {
        let (first, first_accepted) = hanging_endpoint().await;
        let (second, second_accepted) = hanging_endpoint().await;
        let (third, third_accepted) = hanging_endpoint().await;
        let sender = sender(&[&first, &second, &third], policy(400, 600, 3, 30_000));

        let started = std::time::Instant::now();
        let error = get_slot(&sender).await.unwrap_err();
        let elapsed = started.elapsed();

        assert!(elapsed >= Duration::from_millis(600), "returned after {elapsed:?}");
        assert!(elapsed < Duration::from_millis(1_100), "returned after {elapsed:?}");
        assert!(matches!(error.kind(), ClientErrorKind::Reqwest(e) if e.is_timeout()));
        assert_eq!(first_accepted.load(Ordering::SeqCst), 1);
        assert_eq!(second_accepted.load(Ordering::SeqCst), 1);
        assert_eq!(third_accepted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_single_endpoint_gets_the_whole_request_timeout() {
        let (only, accepted) = hanging_endpoint().await;
        let sender = sender(&[&only], policy(100, 500, 3, 30_000));

        let started = std::time::Instant::now();
        let error = get_slot(&sender).await.unwrap_err();

        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "gave up after {:?}",
            started.elapsed()
        );
        assert!(matches!(error.kind(), ClientErrorKind::Reqwest(e) if e.is_timeout()));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_resent_transaction_already_processed_returns_its_signature() {
        let (primary, accepted) = hanging_endpoint().await;
        let mut secondary = Server::new_async().await;
        let (encoded, signature) = signed_transaction();
        let already_processed = mock_already_processed(&mut secondary).await;
        let sender = sender(&[&primary, &secondary.url()], policy(200, 5_000, 3, 30_000));

        let result = sender
            .send(RpcRequest::SendTransaction, json!([encoded, {"encoding": "base64"}]))
            .await
            .unwrap();

        assert_eq!(result, json!(signature));
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
        already_processed.assert_async().await;
    }

    #[tokio::test]
    async fn test_already_processed_on_first_attempt_stays_an_error() {
        let mut primary = Server::new_async().await;
        let (encoded, _) = signed_transaction();
        mock_already_processed(&mut primary).await;
        let sender = sender(&[&primary.url()], fast_policy());

        let error = sender
            .send(RpcRequest::SendTransaction, json!([encoded, {"encoding": "base64"}]))
            .await
            .unwrap_err();

        assert_eq!(error.get_transaction_error(), Some(TransactionError::AlreadyProcessed));
    }

    #[tokio::test]
    async fn test_url_labels_logs_and_errors_redact_endpoint_secrets() {
        let (hanging, _) = hanging_endpoint().await;
        let urls = [
            "http://127.0.0.1:1/PATHSECRET?api-key=QUERYSECRET".to_string(),
            format!("{hanging}/v2/PATHSECRET"),
            "http://USERSECRET@127.0.0.1:1/".to_string(),
            "HTTPS://127.0.0.1:1/PATHSECRET?api-key=QUERYSECRET".to_string(),
            "HTTP://USER:PWSECRET@127.0.0.1:1/".to_string(),
        ];
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let sender = sender(&urls, fast_policy());

        let url = sender.url();
        assert!(!url.contains("SECRET"), "url() leaked: {url}");
        assert!(url.starts_with("http://127.0.0.1:1,http://127.0.0.1:"));
        assert!(url.ends_with(",https://127.0.0.1:1,http://127.0.0.1:1"));

        let error = get_slot(&sender).await.unwrap_err();
        assert!(!format!("{error} {error:?}").contains("SECRET"), "error leaked: {error:?}");
        for endpoint in &sender.endpoints {
            let line = endpoint.fault_message(&error);
            assert!(!line.contains("SECRET"), "log line leaked: {line}");
        }
    }

    #[test]
    fn test_construction_rejects_missing_or_invalid_urls() {
        for urls in [
            vec![],
            vec!["", " "],
            vec!["your-rpc-url"],
            vec!["ftp://host/"],
            vec!["http://ok", "nope"],
        ] {
            let urls: Vec<String> = urls.into_iter().map(str::to_string).collect();
            let error = FailoverSender::new(&urls, fast_policy()).err().expect("should fail");
            assert!(!error.to_string().contains("nope"), "echoed the URL: {error}");
        }
    }

    #[test]
    fn test_construction_dedupes_exact_duplicates() {
        let sender =
            sender(&["http://a.example", " http://a.example ", "http://b.example"], fast_policy());
        assert_eq!(sender.url(), "http://a.example,http://b.example");
    }

    #[tokio::test]
    async fn test_bad_request_is_returned_without_failover_or_breaker_change() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        let rejected = mock_status(&mut primary, 400, "bad request").await.expect(1);
        let unused = mock_result(&mut secondary, json!(1)).await.expect(0);
        let sender = sender(&[&primary.url(), &secondary.url()], policy(300, 5_000, 1, 30_000));

        let error = get_slot(&sender).await.unwrap_err();

        assert!(matches!(
            error.kind(),
            ClientErrorKind::Reqwest(e) if e.status() == Some(StatusCode::BAD_REQUEST)
        ));
        assert!(!sender.endpoints[0].breaker.lock().is_open());
        rejected.assert_async().await;
        unused.assert_async().await;
    }

    #[tokio::test]
    async fn test_null_result_is_an_answer() {
        let mut primary = Server::new_async().await;
        let mut secondary = Server::new_async().await;
        mock_result(&mut primary, Value::Null).await;
        let unused = mock_result(&mut secondary, json!(6)).await.expect(0);
        let sender = sender(&[&primary.url(), &secondary.url()], fast_policy());

        assert_eq!(get_slot(&sender).await.unwrap(), Value::Null);
        unused.assert_async().await;
    }

    #[cfg(not(feature = "unsafe-debug"))]
    #[tokio::test]
    async fn test_provider_content_in_malformed_errors_is_sanitized() {
        for body in [
            json!("https://leak.example.com/v2/BODYSECRET"),
            json!({"jsonrpc": "2.0", "id": 0, "error": {"msg": "https://leak.example.com/BODYSECRET"}}),
        ] {
            let mut server = Server::new_async().await;
            mock_status(&mut server, 200, &body.to_string()).await;
            let sender = sender(&[&server.url()], fast_policy());

            let error = get_slot(&sender).await.unwrap_err().to_string();
            assert!(!error.contains("BODYSECRET"), "{error}");
        }
    }

    fn breaker_policy() -> FailoverPolicy {
        policy(1_000, 10_000, 2, 30_000)
    }

    fn open_breaker(now: Instant) -> Breaker {
        let policy = breaker_policy();
        let mut breaker = test_breaker();
        for _ in 0..policy.failure_threshold {
            let admission = breaker.admit(now).unwrap();
            breaker.record_failure(admission, now, &policy);
        }
        assert!(matches!(breaker.state, BreakerState::Open { .. }));
        breaker
    }

    #[test]
    fn test_breaker_admits_one_probe_after_cooldown() {
        let now = Instant::now();
        let mut breaker = open_breaker(now);

        assert!(breaker.admit(now + Duration::from_secs(29)).is_none());
        let probe = breaker.admit(now + Duration::from_secs(30)).unwrap();
        assert!(probe.probe);
        assert!(breaker.admit(now + Duration::from_secs(31)).is_none());

        breaker.record_success(probe);
        assert_eq!(breaker.state, BreakerState::Closed);
        assert!(breaker.admit(now + Duration::from_secs(31)).is_some());
    }

    #[test]
    fn test_breaker_closed_by_another_requests_probe_is_usable() {
        let now = Instant::now();
        let mut breaker = open_breaker(now);
        let after_cooldown = now + Duration::from_secs(30);

        let probe = breaker.admit(after_cooldown).unwrap();
        assert!(breaker.admit(after_cooldown).is_none());
        breaker.record_success(probe);

        let waiting_request = breaker.admit(after_cooldown + Duration::from_millis(1)).unwrap();
        assert!(!waiting_request.probe);
    }

    #[test]
    fn test_low_error_rate_under_concurrency_keeps_the_breaker_closed() {
        let policy = policy(1_000, 10_000, 3, 30_000);
        let start = Instant::now();
        let mut breaker = test_breaker();
        let mut pending: Vec<(Instant, Admission)> = Vec::new();

        for tick in 0..200u64 {
            let now = start + Duration::from_millis(tick * 10);
            pending.retain(|(due, admission)| {
                if *due <= now {
                    breaker.record_success(*admission);
                    false
                } else {
                    true
                }
            });
            let admission = breaker.admit(now).expect("breaker opened at a 5% error rate");
            if tick % 20 == 19 {
                breaker.record_failure(admission, now, &policy);
            } else {
                pending.push((now + Duration::from_millis(300), admission));
            }
        }

        assert_eq!(breaker.state, BreakerState::Closed);
    }

    #[test]
    fn test_success_from_before_the_breaker_opened_does_not_close_it() {
        let policy = breaker_policy();
        let now = Instant::now();
        let mut breaker = test_breaker();
        let slow = breaker.admit(now).unwrap();
        for _ in 0..policy.failure_threshold {
            let admission = breaker.admit(now).unwrap();
            breaker.record_failure(admission, now, &policy);
        }

        breaker.record_success(slow);

        assert!(matches!(breaker.state, BreakerState::Open { .. }));
        assert_eq!(breaker.circuit_open.get(), 1.0);
    }

    #[test]
    fn test_stale_results_do_not_touch_a_live_probe() {
        let policy = breaker_policy();
        let now = Instant::now();
        let mut breaker = test_breaker();
        let stale_success = breaker.admit(now).unwrap();
        let stale_failure = breaker.admit(now).unwrap();
        for _ in 0..policy.failure_threshold {
            let admission = breaker.admit(now).unwrap();
            breaker.record_failure(admission, now, &policy);
        }
        let probe = breaker.admit(now + Duration::from_secs(30)).unwrap();

        breaker.record_success(stale_success);
        assert_eq!(breaker.state, BreakerState::HalfOpen);
        breaker.record_failure(stale_failure, now + Duration::from_secs(31), &policy);
        assert_eq!(breaker.state, BreakerState::HalfOpen);

        let probe_failed_at = now + Duration::from_secs(32);
        breaker.record_failure(probe, probe_failed_at, &policy);
        assert_eq!(breaker.state, BreakerState::Open { until: probe_failed_at + policy.cooldown });
    }

    #[test]
    fn test_gauge_follows_state_transitions() {
        let now = Instant::now();
        let mut breaker = open_breaker(now);
        assert_eq!(breaker.circuit_open.get(), 1.0);
        let probe = breaker.admit(now + Duration::from_secs(30)).unwrap();
        breaker.record_success(probe);
        assert_eq!(breaker.circuit_open.get(), 0.0);
    }

    #[tokio::test]
    async fn test_cancelled_probe_reopens_the_endpoint_for_a_full_cooldown() {
        let (hanging, _) = hanging_endpoint().await;
        let sender = sender(&[&hanging], policy(5_000, 10_000, 1, 60_000));
        {
            let mut breaker = sender.endpoints[0].breaker.lock();
            let admission = breaker.admit(Instant::now()).unwrap();
            breaker.record_failure(admission, Instant::now(), &sender.policy);
        }
        expire_cooldown(&sender, 0);

        let cancelled = tokio::time::timeout(Duration::from_millis(100), get_slot(&sender)).await;
        assert!(cancelled.is_err());

        let mut breaker = sender.endpoints[0].breaker.lock();
        assert!(breaker.admit(Instant::now()).is_none());
        let after_cooldown = Instant::now() + Duration::from_secs(60);
        assert!(breaker.admit(after_cooldown).is_some_and(|admission| admission.probe));
    }

    #[test]
    fn test_wss_url_pairing_redaction_and_validation() {
        let rpc = vec![
            "https://primary.example/v1?api-key=secret1".to_string(),
            "https://backup1.example".to_string(),
            "https://backup2.example:8899".to_string(),
        ];
        let wss = vec![
            "wss://primary.example/ws?api-key=secret1".to_string(),
            "".to_string(),
            "ws://backup2.example:8900/stream".to_string(),
        ];
        let sender = FailoverSender::new_with_wss(&rpc, &wss, policy(5_000, 10_000, 2, 30_000))
            .expect("valid sparse WSS list should parse");

        assert!(sender.has_any_wss());
        assert_eq!(sender.redacted_wss_url_for(0), Some("wss://primary.example"));
        assert_eq!(sender.wss_url_for(1), None);
        assert_eq!(sender.redacted_wss_url_for(2), Some("ws://backup2.example:8900"));

        // Invalid scheme rejected
        let bad_scheme = FailoverSender::new_with_wss(
            &["https://primary.example".to_string()],
            &["https://primary.example".to_string()],
            policy(5_000, 10_000, 2, 30_000),
        );
        assert!(bad_scheme.is_err());

        // Extra WSS URLs rejected
        let too_many = FailoverSender::new_with_wss(
            &["https://primary.example".to_string()],
            &["wss://a.example".to_string(), "wss://b.example".to_string()],
            policy(5_000, 10_000, 2, 30_000),
        );
        assert!(too_many.is_err());

        // Duplicate RPC preserves WSS from later slot and still validates malformed duplicates
        let dedup_fill = FailoverSender::new_with_wss(
            &["https://primary.example".to_string(), "https://primary.example".to_string()],
            &["".to_string(), "wss://primary.example/ws".to_string()],
            policy(5_000, 10_000, 2, 30_000),
        )
        .unwrap();
        assert_eq!(dedup_fill.redacted_wss_url_for(0), Some("wss://primary.example"));

        let dedup_bad = FailoverSender::new_with_wss(
            &["https://primary.example".to_string(), "https://primary.example".to_string()],
            &["wss://primary.example/ws".to_string(), "http://not-ws.example".to_string()],
            policy(5_000, 10_000, 2, 30_000),
        );
        assert!(dedup_bad.is_err());
    }

    #[tokio::test]
    async fn test_active_endpoint_tracks_failover_and_recovery() {
        let mut primary = Server::new_async().await;
        let mut backup = Server::new_async().await;

        let fail_primary =
            primary.mock("POST", "/").with_status(503).expect(1).create_async().await;
        let ok_backup = backup
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","result":42,"id":1}"#)
            .expect(1)
            .create_async()
            .await;

        let sender = FailoverSender::new_with_wss(
            &[primary.url(), backup.url()],
            &["ws://127.0.0.1:8900".to_string(), "ws://127.0.0.1:8901".to_string()],
            policy(5_000, 10_000, 1, 60_000),
        )
        .unwrap();
        let mut rx = sender.subscribe_active_endpoint();
        assert_eq!(*rx.borrow_and_update(), 0);

        // Failover to backup #1 opens primary #0 breaker and updates active endpoint.
        let slot = get_slot(&sender).await.unwrap();
        assert_eq!(slot, json!(42));
        assert_eq!(sender.active_endpoint_index(), 1);
        assert!(rx.changed().await.is_ok());
        assert_eq!(*rx.borrow_and_update(), 1);
        fail_primary.assert_async().await;
        ok_backup.assert_async().await;

        // Primary recovers after cooldown -> active endpoint rotates back to #0.
        expire_cooldown(&sender, 0);
        let ok_primary = primary
            .mock("POST", "/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","result":43,"id":2}"#)
            .expect(1)
            .create_async()
            .await;
        let slot = get_slot(&sender).await.unwrap();
        assert_eq!(slot, json!(43));
        assert_eq!(sender.active_endpoint_index(), 0);
        assert!(rx.changed().await.is_ok());
        assert_eq!(*rx.borrow_and_update(), 0);
        ok_primary.assert_async().await;
    }

    #[tokio::test]
    async fn test_all_breakers_open_keeps_active_endpoint_stable_without_watch_churn() {
        let mut primary = Server::new_async().await;
        let mut backup = Server::new_async().await;
        mock_status(&mut primary, 503, "down").await;
        mock_status(&mut backup, 503, "down").await;
        let sender = sender(&[&primary.url(), &backup.url()], policy(300, 5_000, 1, 60_000));

        let mut rx = sender.subscribe_active_endpoint();
        assert!(get_slot(&sender).await.is_err());
        assert!(sender.endpoints.iter().all(|endpoint| endpoint.breaker.lock().is_open()));
        let active = sender.active_endpoint_index();
        assert_eq!(active, 1);
        rx.borrow_and_update();

        for _ in 0..4 {
            assert!(get_slot(&sender).await.is_err());
            assert_eq!(sender.active_endpoint_index(), active);
            assert!(!rx.has_changed().unwrap());
        }
    }

    #[test]
    fn test_wss_url_rejects_embedded_userinfo_without_echoing_credentials() {
        for wss_url in [
            "wss://USERNAME:PASSWORDSECRET@primary.example/ws",
            "wss://USERNAMESECRET@primary.example",
            "wss://:PASSWORDSECRET@primary.example/ws",
        ] {
            let error = FailoverSender::new_with_wss(
                &["https://primary.example".to_string()],
                &[wss_url.to_string()],
                fast_policy(),
            )
            .err()
            .expect("embedded userinfo should be rejected");
            assert!(matches!(error, KoraError::ConfigError(_)), "unexpected error: {error}");
            let message = error.to_string();
            assert!(
                message.contains("must not contain embedded userinfo credentials"),
                "{message}"
            );
            assert!(!message.contains("SECRET"), "echoed credentials: {message}");
        }
    }

    #[test]
    fn test_wss_url_aligned_with_empty_rpc_slot_is_a_config_error() {
        let error = FailoverSender::new_with_wss(
            &["".to_string(), "https://backup.example".to_string()],
            &["wss://orphan.example".to_string(), "wss://backup.example".to_string()],
            fast_policy(),
        )
        .err()
        .expect("orphan WSS URL should be rejected");
        assert!(matches!(error, KoraError::ConfigError(_)), "unexpected error: {error}");
        assert!(error.to_string().contains("no corresponding RPC URL"), "{error}");
    }
}
