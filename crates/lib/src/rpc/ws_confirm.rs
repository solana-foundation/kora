use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use futures_util::StreamExt;
use parking_lot::Mutex;
use solana_client::{
    client_error::Result as ClientResult,
    nonblocking::{
        pubsub_client::{PubsubClient, PubsubClientError},
        rpc_client::RpcClient,
    },
    rpc_config::{RpcSendTransactionConfig, RpcSignatureSubscribeConfig},
    rpc_request::RpcError,
    rpc_response::RpcSignatureResult,
};
use solana_commitment_config::CommitmentConfig;
use solana_rpc_client::rpc_client::SerializableTransaction;
use solana_sdk::{
    hash::Hash,
    signature::Signature,
    transaction::{TransactionError, VersionedTransaction},
};
use tokio::{
    sync::{oneshot, watch, Notify, Semaphore},
    task::JoinHandle,
    time::Instant,
};

use crate::sanitize_error;

use super::failover::FailoverSender;

const MAX_CONCURRENT_SUBSCRIPTIONS: usize = 256;
const MAX_CONSECUTIVE_HTTP_POLL_FAILURES: usize = 5;
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const DEFAULT_WS_FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const UNSUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const STABLE_CONNECTION_DURATION: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug)]
struct WsTimings {
    poll_interval: Duration,
    ws_fallback_poll_interval: Duration,
    connect_timeout: Duration,
    subscribe_timeout: Duration,
    initial_backoff: Duration,
    max_backoff: Duration,
    max_subscriptions: usize,
}

impl Default for WsTimings {
    fn default() -> Self {
        Self {
            poll_interval: DEFAULT_POLL_INTERVAL,
            ws_fallback_poll_interval: DEFAULT_WS_FALLBACK_POLL_INTERVAL,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            subscribe_timeout: DEFAULT_SUBSCRIBE_TIMEOUT,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            max_subscriptions: MAX_CONCURRENT_SUBSCRIPTIONS,
        }
    }
}

#[derive(Clone)]
struct ActiveConnection {
    generation: u64,
    endpoint_index: usize,
    client: Arc<PubsubClient>,
}

struct WsClientInner {
    failover: Arc<FailoverSender>,
    connection_tx: watch::Sender<Option<ActiveConnection>>,
    subscription_permits: Arc<Semaphore>,
    broken_notify: Notify,
    shutdown_tx: watch::Sender<bool>,
    next_generation: AtomicU64,
    timings: WsTimings,
}

impl WsClientInner {
    fn current_connection(&self) -> Option<ActiveConnection> {
        self.connection_tx.borrow().clone()
    }

    fn set_connection(&self, conn: Option<ActiveConnection>) {
        self.connection_tx.send_replace(conn);
    }

    fn mark_connection_broken(&self, generation: u64) {
        let cleared = self.connection_tx.send_if_modified(|current| {
            if current.as_ref().is_some_and(|conn| conn.generation == generation) {
                *current = None;
                true
            } else {
                false
            }
        });
        if cleared {
            self.broken_notify.notify_one();
        }
    }

    fn is_shutdown(&self) -> bool {
        *self.shutdown_tx.borrow()
    }
}

/// Ensures rustls has a default CryptoProvider installed when both `ring` and `aws-lc-rs`
/// are present in the dependency graph; without this `tokio-tungstenite` panics on `wss://`.
fn ensure_rustls_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// Optional WebSocket confirmation client that follows `FailoverSender`'s active endpoint.
///
/// When a WSS subscription is active, confirmations resolve directly from `signatureNotification`
/// with zero HTTPS status polls; a slow HTTPS safety-net poll (2 s) handles expired blockhashes or
/// silently dropped notifications, and any WSS outage or missing backup WSS falls back immediately
/// to 500 ms HTTPS polling.
pub struct WsConfirmationClient {
    inner: Arc<WsClientInner>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl WsConfirmationClient {
    pub fn new(failover: Arc<FailoverSender>) -> Self {
        Self::create(failover, WsTimings::default())
    }

    #[cfg(test)]
    fn with_timings(failover: Arc<FailoverSender>, timings: WsTimings) -> Self {
        Self::create(failover, timings)
    }

    fn create(failover: Arc<FailoverSender>, timings: WsTimings) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        let (connection_tx, _) = watch::channel(None);
        let inner = Arc::new(WsClientInner {
            failover,
            connection_tx,
            subscription_permits: Arc::new(Semaphore::new(timings.max_subscriptions)),
            broken_notify: Notify::new(),
            shutdown_tx,
            next_generation: AtomicU64::new(0),
            timings,
        });
        Self { inner, supervisor: Mutex::new(None) }
    }

    pub fn start(&self) {
        let mut guard = self.supervisor.lock();
        if guard.is_some() || self.inner.is_shutdown() {
            return;
        }
        ensure_rustls_crypto_provider();
        for label in self.inner.failover.endpoints_missing_wss() {
            log::warn!(
                "{label} has no WSS URL configured; transaction confirmation will fall back to HTTP polling while active"
            );
        }
        let shutdown_rx = self.inner.shutdown_tx.subscribe();
        *guard = Some(tokio::spawn(run_supervisor(Arc::clone(&self.inner), shutdown_rx)));
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown_tx.send_replace(true);
        self.inner.set_connection(None);
        let Some(mut handle) = self.supervisor.lock().take() else {
            return;
        };
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut handle).await.is_err() {
            log::warn!(
                "Timed out after {}s stopping WSS supervisor; aborting task",
                SHUTDOWN_TIMEOUT.as_secs()
            );
            handle.abort();
        }
    }

    pub async fn send_and_confirm_transaction(
        &self,
        rpc_client: &RpcClient,
        transaction: &VersionedTransaction,
    ) -> ClientResult<Signature> {
        self.start();
        let commitment = rpc_client.commitment();
        let send_config = RpcSendTransactionConfig {
            preflight_commitment: Some(commitment.commitment),
            ..RpcSendTransactionConfig::default()
        };

        // Start listening before sendTransaction so even a fast notification is buffered.
        let conn_rx = self.inner.connection_tx.subscribe();
        let ws_sub = transaction
            .signatures
            .first()
            .and_then(|sig| self.subscribe_signature(*sig, commitment));

        let (latest_blockhash, signature) = tokio::join!(
            async {
                if transaction.uses_durable_nonce() {
                    rpc_client
                        .get_latest_blockhash_with_commitment(CommitmentConfig::processed())
                        .await
                        .map(|v| v.0)
                } else {
                    Ok(*transaction.get_recent_blockhash())
                }
            },
            rpc_client.send_transaction_with_config(transaction, send_config),
        );
        let latest_blockhash = latest_blockhash?;
        let signature = signature?;

        self.wait_for_confirmation(rpc_client, signature, latest_blockhash, ws_sub, conn_rx).await
    }

    async fn wait_for_confirmation(
        &self,
        rpc_client: &RpcClient,
        signature: Signature,
        latest_blockhash: Hash,
        ws_sub: Option<SignatureSubscription>,
        mut conn_rx: watch::Receiver<Option<ActiveConnection>>,
    ) -> ClientResult<Signature> {
        let commitment = rpc_client.commitment();
        // A connection may have become available during sendTransaction.
        let mut ws_sub = ws_sub.or_else(|| self.subscribe_signature(signature, commitment));
        let mut consecutive_failures = 0;
        let mut wait_started = Instant::now();
        // Poll immediately only if we have no subscription.
        let mut check_now = ws_sub.is_none();

        loop {
            if !check_now {
                let acked = ws_sub.as_ref().is_some_and(SignatureSubscription::is_acked);
                let interval = if acked {
                    self.inner.timings.ws_fallback_poll_interval
                } else {
                    self.inner.timings.poll_interval
                };

                tokio::select! {
                    biased;
                    res = wait_ws(&mut ws_sub, signature) => match res {
                        Ok(result) => return result,
                        Err(closed_gen) => {
                            ws_sub = self.resubscribe_if_newer(
                                &mut conn_rx,
                                closed_gen,
                                signature,
                                commitment,
                            );
                        }
                    },
                    _ = conn_rx.changed() => {
                        let generation = conn_rx.borrow_and_update().as_ref().map(|c| c.generation);
                        if ws_sub.as_ref().map(|sub| sub.generation) == generation {
                            continue;
                        }
                        let had_sub = if let Some(old_sub) = ws_sub.take() {
                            if let Some(result) = old_sub.close_and_drain(signature) {
                                return result;
                            }
                            true
                        } else {
                            false
                        };
                        ws_sub = self.subscribe_signature(signature, commitment);
                        if !had_sub {
                            continue;
                        }
                        // Reconcile over HTTPS in case the transaction landed during the gap.
                    }
                    _ = tokio::time::sleep_until(wait_started + interval) => {
                        // An acknowledgement during the short wait extends the same deadline.
                        if !acked && ws_sub.as_ref().is_some_and(SignatureSubscription::is_acked) {
                            continue;
                        }
                    }
                }
            }

            let http_result = match self
                .race_http_poll(
                    rpc_client,
                    signature,
                    &latest_blockhash,
                    commitment,
                    &mut ws_sub,
                    &mut conn_rx,
                )
                .await
            {
                PollRace::Ws(result) => return result,
                PollRace::Http(result) => result,
            };

            match http_result {
                Ok(Some(result)) => return result,
                Ok(None) => consecutive_failures = 0,
                Err(e) if ws_sub.is_none() => return Err(e),
                Err(e) => {
                    consecutive_failures += 1;
                    log::warn!(
                        "HTTP confirmation poll failed for {signature} ({consecutive_failures}/{}): {}",
                        MAX_CONSECUTIVE_HTTP_POLL_FAILURES,
                        sanitize_error!(e)
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_HTTP_POLL_FAILURES {
                        return Err(e);
                    }
                }
            }
            check_now = false;
            wait_started = Instant::now();
        }
    }

    async fn race_http_poll(
        &self,
        rpc_client: &RpcClient,
        signature: Signature,
        latest_blockhash: &Hash,
        commitment: CommitmentConfig,
        ws_sub: &mut Option<SignatureSubscription>,
        conn_rx: &mut watch::Receiver<Option<ActiveConnection>>,
    ) -> PollRace {
        // Keep listening (including on any newer connection generation) while HTTP is in flight.
        let poll = poll_http_once(rpc_client, &signature, latest_blockhash, commitment);
        tokio::pin!(poll);
        loop {
            tokio::select! {
                biased;
                res = wait_ws(ws_sub, signature) => match res {
                    Ok(result) => return PollRace::Ws(result),
                    Err(closed_gen) => {
                        *ws_sub = self.resubscribe_if_newer(
                            conn_rx,
                            closed_gen,
                            signature,
                            commitment,
                        );
                    }
                },
                result = &mut poll => return PollRace::Http(result),
            }
        }
    }

    fn resubscribe_if_newer(
        &self,
        conn_rx: &mut watch::Receiver<Option<ActiveConnection>>,
        closed_generation: u64,
        signature: Signature,
        commitment: CommitmentConfig,
    ) -> Option<SignatureSubscription> {
        let is_newer = conn_rx
            .borrow_and_update()
            .as_ref()
            .is_some_and(|conn| conn.generation != closed_generation);
        is_newer.then(|| self.subscribe_signature(signature, commitment)).flatten()
    }

    fn subscribe_signature(
        &self,
        signature: Signature,
        commitment: CommitmentConfig,
    ) -> Option<SignatureSubscription> {
        let active = self.inner.current_connection()?;
        if active.endpoint_index != self.inner.failover.active_endpoint_index() {
            return None;
        }
        let permit = Arc::clone(&self.inner.subscription_permits).try_acquire_owned().ok()?;
        let endpoint_index = active.endpoint_index;
        let generation = active.generation;
        let client = active.client;
        let inner = Arc::clone(&self.inner);
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();

        let (mut notified_tx, notified_rx) = oneshot::channel();
        let acked = Arc::new(AtomicBool::new(false));
        let acked_task = Arc::clone(&acked);

        tokio::spawn(async move {
            let _permit = permit;
            let config = RpcSignatureSubscribeConfig {
                commitment: Some(commitment),
                enable_received_notification: Some(false),
            };

            // Bound subscribe acknowledgement so a wedged server cannot pin permits or old
            // connections forever. Timing out evicts this generation because dropping
            // `signature_subscribe`'s receiver closes `PubsubClient`'s shared WS loop.
            let subscribe_result = tokio::select! {
                res = client.signature_subscribe(&signature, Some(config)) => Some(res),
                _ = tokio::time::sleep(inner.timings.subscribe_timeout) => {
                    log::warn!(
                        "WS signatureSubscribe timed out on endpoint #{endpoint_index}; rotating connection"
                    );
                    inner.mark_connection_broken(generation);
                    None
                }
                _ = wait_shutdown(&mut shutdown_rx) => None,
            };

            let Some(subscribe_result) = subscribe_result else {
                return;
            };

            let (mut stream, unsubscribe) = match subscribe_result {
                Ok(pair) => {
                    acked_task.store(true, Ordering::Release);
                    pair
                }
                Err(e) => {
                    if matches!(
                        e,
                        PubsubClientError::ConnectionClosed(_) | PubsubClientError::WsError(_)
                    ) {
                        inner.mark_connection_broken(generation);
                    }
                    log::debug!(
                        "WS signatureSubscribe failed for {signature}: {}",
                        sanitize_error!(e)
                    );
                    return;
                }
            };

            if notified_tx.is_closed() {
                drop(stream);
                unsubscribe_or_rotate(&inner, generation, unsubscribe()).await;
                return;
            }

            loop {
                tokio::select! {
                    maybe_notification = stream.next() => {
                        match maybe_notification {
                            Some(response) => match response.value {
                                RpcSignatureResult::ProcessedSignature(result) => {
                                    let outcome = match result.err {
                                        None => Ok(()),
                                        Some(err) => Err(err.into()),
                                    };
                                    let _ = notified_tx.send(outcome);
                                    // Always unsubscribe so `solana-pubsub-client` removes the
                                    // entry from its internal `subscriptions` map.
                                    drop(stream);
                                    unsubscribe_or_rotate(&inner, generation, unsubscribe()).await;
                                    break;
                                }
                                RpcSignatureResult::ReceivedSignature(_) => {
                                    // Ignore preliminary received notifications until the
                                    // requested commitment level is reached.
                                }
                            },
                            None => {
                                if !inner.is_shutdown() {
                                    inner.mark_connection_broken(generation);
                                }
                                break;
                            }
                        }
                    }
                    _ = notified_tx.closed() => {
                        drop(stream);
                        unsubscribe_or_rotate(&inner, generation, unsubscribe()).await;
                        break;
                    }
                    _ = wait_shutdown(&mut shutdown_rx) => {
                        drop(stream);
                        break;
                    }
                }
            }
        });

        Some(SignatureSubscription { generation, acked, notified_rx })
    }
}

impl Drop for WsConfirmationClient {
    fn drop(&mut self) {
        self.inner.shutdown_tx.send_replace(true);
        self.inner.set_connection(None);
    }
}

struct SignatureSubscription {
    generation: u64,
    acked: Arc<AtomicBool>,
    notified_rx: oneshot::Receiver<Result<(), TransactionError>>,
}

impl SignatureSubscription {
    fn is_acked(&self) -> bool {
        self.acked.load(Ordering::Acquire)
    }

    /// Closes the receiver and returns any notification already delivered before drop.
    fn close_and_drain(mut self, signature: Signature) -> Option<ClientResult<Signature>> {
        self.notified_rx.close();
        self.notified_rx
            .try_recv()
            .ok()
            .map(|result| result.map(|()| signature).map_err(Into::into))
    }
}

async fn poll_http_once(
    rpc_client: &RpcClient,
    signature: &Signature,
    latest_blockhash: &Hash,
    commitment: CommitmentConfig,
) -> ClientResult<Option<ClientResult<Signature>>> {
    if let Some(result) = check_signature_status(rpc_client, signature, commitment).await? {
        return Ok(Some(result));
    }

    if !rpc_client.is_blockhash_valid(latest_blockhash, CommitmentConfig::processed()).await? {
        if let Some(result) = check_signature_status(rpc_client, signature, commitment).await? {
            return Ok(Some(result));
        }
        return Ok(Some(Err(RpcError::ForUser(
            "unable to confirm transaction. This can happen in situations \
             such as transaction expiration and insufficient fee-payer funds"
                .to_string(),
        )
        .into())));
    }

    Ok(None)
}

async fn check_signature_status(
    rpc_client: &RpcClient,
    signature: &Signature,
    commitment: CommitmentConfig,
) -> ClientResult<Option<ClientResult<Signature>>> {
    match rpc_client.get_signature_status_with_commitment(signature, commitment).await? {
        Some(Ok(())) => Ok(Some(Ok(*signature))),
        Some(Err(e)) => Ok(Some(Err(e.into()))),
        None => Ok(None),
    }
}

enum PollRace {
    Ws(ClientResult<Signature>),
    Http(ClientResult<Option<ClientResult<Signature>>>),
}

/// A notification for this signature and commitment remains valid across endpoint changes.
/// Only a closed subscription needs reconciliation; returns the closed generation on `Err`.
async fn wait_ws(
    ws_sub: &mut Option<SignatureSubscription>,
    signature: Signature,
) -> Result<ClientResult<Signature>, u64> {
    let Some(sub) = ws_sub.as_mut() else {
        return std::future::pending().await;
    };
    let generation = sub.generation;
    let res = (&mut sub.notified_rx).await;
    *ws_sub = None;
    match res {
        Ok(result) => Ok(result.map(|()| signature).map_err(Into::into)),
        Err(_) => Err(generation),
    }
}

async fn wait_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    let _ = shutdown_rx.wait_for(|v| *v).await;
}

/// Evicts this connection generation if `signatureUnsubscribe` stalls so `solana-pubsub-client`'s
/// internal `requests_unsubscribe` map cannot grow unboundedly.
async fn unsubscribe_or_rotate(
    inner: &WsClientInner,
    generation: u64,
    unsubscribe: impl std::future::Future<Output = ()>,
) {
    if tokio::time::timeout(UNSUBSCRIBE_TIMEOUT, unsubscribe).await.is_err() {
        inner.mark_connection_broken(generation);
    }
}

fn jittered_backoff(base: Duration) -> Duration {
    let max_jitter_ms = (base.as_millis() as u64) / 5;
    if max_jitter_ms == 0 {
        return base;
    }
    base + Duration::from_millis(rand::random::<u64>() % max_jitter_ms)
}

async fn run_supervisor(inner: Arc<WsClientInner>, mut shutdown_rx: watch::Receiver<bool>) {
    let mut active_rx = inner.failover.subscribe_active_endpoint();
    let mut last_endpoint: Option<usize> = None;
    let mut backoff = inner.timings.initial_backoff;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let endpoint_index = *active_rx.borrow_and_update();
        if last_endpoint != Some(endpoint_index) {
            backoff = inner.timings.initial_backoff;
            last_endpoint = Some(endpoint_index);
        }

        let Some(wss_url) = inner.failover.wss_url_for(endpoint_index).cloned() else {
            tokio::select! {
                _ = active_rx.changed() => continue,
                _ = wait_shutdown(&mut shutdown_rx) => break,
            }
        };

        let redacted =
            inner.failover.redacted_wss_url_for(endpoint_index).unwrap_or("<unknown>").to_string();

        let connect_result = tokio::select! {
            res = tokio::time::timeout(
                inner.timings.connect_timeout,
                PubsubClient::new(wss_url.as_str()),
            ) => res,
            _ = active_rx.changed() => continue,
            _ = wait_shutdown(&mut shutdown_rx) => break,
        };

        let failure = match connect_result {
            Ok(Ok(client)) => {
                let connected_at = Instant::now();
                let generation = inner.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
                inner.set_connection(Some(ActiveConnection {
                    generation,
                    endpoint_index,
                    client: Arc::new(client),
                }));
                log::info!(
                    "Connected Solana WSS endpoint #{endpoint_index} ({redacted}) for confirmation notifications"
                );

                loop {
                    tokio::select! {
                        _ = active_rx.changed() => {
                            if *active_rx.borrow_and_update() != endpoint_index {
                                inner.set_connection(None);
                                break;
                            }
                        }
                        _ = inner.broken_notify.notified() => {
                            let still_current = inner
                                .current_connection()
                                .is_some_and(|c| c.generation == generation);
                            if !still_current {
                                // Only reset backoff if the connection stayed healthy long enough;
                                // flapping accept-then-drop servers must still back off.
                                if connected_at.elapsed() >= STABLE_CONNECTION_DURATION {
                                    backoff = inner.timings.initial_backoff;
                                }
                                let wait = jittered_backoff(backoff);
                                log::warn!(
                                    "Solana WSS endpoint #{endpoint_index} ({redacted}) disconnected; reconnecting in {:?}",
                                    wait
                                );
                                if sleep_or_interrupt(wait, &mut active_rx, &mut shutdown_rx).await {
                                    return;
                                }
                                backoff = (backoff * 2).min(inner.timings.max_backoff);
                                break;
                            }
                        }
                        _ = wait_shutdown(&mut shutdown_rx) => {
                            inner.set_connection(None);
                            return;
                        }
                    }
                }
                continue;
            }
            Ok(Err(e)) => format!(
                "Failed to connect Solana WSS endpoint #{endpoint_index} ({redacted}): {}",
                sanitize_error!(e)
            ),
            Err(_) => {
                format!("Timed out connecting Solana WSS endpoint #{endpoint_index} ({redacted})")
            }
        };
        let wait = jittered_backoff(backoff);
        log::warn!("{failure}; retrying in {wait:?} (HTTP polling fallback active)");
        if sleep_or_interrupt(wait, &mut active_rx, &mut shutdown_rx).await {
            break;
        }
        backoff = (backoff * 2).min(inner.timings.max_backoff);
    }

    inner.set_connection(None);
}

async fn sleep_or_interrupt(
    duration: Duration,
    active_rx: &mut watch::Receiver<usize>,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => false,
        _ = active_rx.changed() => false,
        _ = wait_shutdown(shutdown_rx) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rpc::failover::{FailoverPolicy, SharedFailoverSender},
        tests::ws_mock::{MockWsBehavior, MockWsServer},
    };
    use mockito::Server;
    use serde_json::{json, Value};
    use solana_client::client_error::{reqwest::StatusCode, ClientErrorKind};
    use solana_rpc_client::rpc_client::RpcClientConfig;
    use solana_sdk::{
        signature::Keypair,
        signer::Signer,
        transaction::{Transaction, VersionedTransaction},
    };
    use solana_system_interface::instruction::transfer;
    use tokio::net::TcpListener;

    fn test_signed_tx() -> VersionedTransaction {
        let kp = Keypair::new();
        let ix = transfer(&kp.pubkey(), &kp.pubkey(), 1);
        VersionedTransaction::from(Transaction::new_signed_with_payer(
            &[ix],
            Some(&kp.pubkey()),
            &[&kp],
            Hash::new_unique(),
        ))
    }

    fn fast_policy(cooldown_ms: u64) -> FailoverPolicy {
        FailoverPolicy {
            attempt_timeout: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
            failure_threshold: 1,
            cooldown: Duration::from_millis(cooldown_ms),
        }
    }

    fn rpc_request(server: &mut Server, method: &str) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(format!(r#""method"\s*:\s*"{method}""#)))
    }

    fn mock_rpc(server: &mut Server, method: &str, result: Value) -> mockito::Mock {
        rpc_request(server, method)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "result": result, "id": 1}).to_string())
            .expect(1)
            .create()
    }

    fn mock_rpc_503(server: &mut Server, method: &str, count: usize) -> mockito::Mock {
        rpc_request(server, method).with_status(503).expect(count).create()
    }

    fn mock_http_send_pending_then_confirmed(
        server: &mut Server,
        sig: &Signature,
    ) -> [mockito::Mock; 4] {
        [
            mock_rpc(server, "sendTransaction", json!(sig.to_string())),
            mock_rpc(
                server,
                "getSignatureStatuses",
                json!({"context": {"slot": 99}, "value": [null]}),
            ),
            mock_rpc(server, "isBlockhashValid", json!({"context": {"slot": 99}, "value": true})),
            mock_rpc(
                server,
                "getSignatureStatuses",
                json!({
                    "context": {"slot": 100},
                    "value": [{
                        "slot": 100,
                        "confirmations": 1,
                        "status": {"Ok": null},
                        "err": null,
                        "confirmationStatus": "confirmed"
                    }]
                }),
            ),
        ]
    }

    fn build_clients(
        rpc_urls: &[String],
        wss_urls: &[String],
        cooldown_ms: u64,
        timings: WsTimings,
    ) -> (Arc<FailoverSender>, RpcClient, WsConfirmationClient) {
        let sender = Arc::new(
            FailoverSender::new_with_wss(rpc_urls, wss_urls, fast_policy(cooldown_ms)).unwrap(),
        );
        let rpc_client = RpcClient::new_sender(
            SharedFailoverSender(Arc::clone(&sender)),
            RpcClientConfig::with_commitment(CommitmentConfig::confirmed()),
        );
        let ws_client = WsConfirmationClient::with_timings(Arc::clone(&sender), timings);
        (sender, rpc_client, ws_client)
    }

    async fn wait_for_connected_endpoint(ws: &WsConfirmationClient, expected: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if ws.inner.current_connection().is_some_and(|c| c.endpoint_index == expected) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("WS did not connect to endpoint #{expected} in time");
    }

    #[test]
    fn test_close_and_drain_preserves_concurrent_notification() {
        let sig = Signature::new_unique();
        for outcome in [Ok(()), Err(TransactionError::AccountNotFound)] {
            let (tx, rx) = oneshot::channel();
            tx.send(outcome.clone()).unwrap();
            let sub = SignatureSubscription {
                generation: 1,
                acked: Arc::new(AtomicBool::new(true)),
                notified_rx: rx,
            };
            let drained = sub.close_and_drain(sig).expect("buffered outcome must be preserved");
            match outcome {
                Ok(()) => assert_eq!(drained.unwrap(), sig),
                Err(err) => assert_eq!(drained.unwrap_err().get_transaction_error(), Some(err)),
            }
        }

        let (tx, rx) = oneshot::channel();
        let sub = SignatureSubscription {
            generation: 1,
            acked: Arc::new(AtomicBool::new(true)),
            notified_rx: rx,
        };
        assert!(sub.close_and_drain(sig).is_none());
        assert!(tx.is_closed());
    }

    #[tokio::test]
    async fn test_buffered_ws_result_wins_over_connection_change() {
        let (_, _, ws_client) = build_clients(
            &["http://127.0.0.1:8899".to_string()],
            &[],
            30_000,
            WsTimings::default(),
        );
        let rpc_client = RpcClient::new_mock("fails".to_string());
        let sig = Signature::new_unique();

        for outcome in [Ok(()), Err(TransactionError::AccountNotFound)] {
            let conn_rx = ws_client.inner.connection_tx.subscribe();
            let (notified_tx, notified_rx) = oneshot::channel();
            let sub = SignatureSubscription {
                generation: 1,
                acked: Arc::new(AtomicBool::new(true)),
                notified_rx,
            };
            // Both the notification and the disconnect are ready when sendTransaction returns.
            notified_tx.send(outcome.clone()).unwrap();
            ws_client.inner.set_connection(None);

            let result = ws_client
                .wait_for_confirmation(&rpc_client, sig, Hash::new_unique(), Some(sub), conn_rx)
                .await;
            match outcome {
                Ok(()) => assert_eq!(result.unwrap(), sig),
                Err(err) => assert_eq!(result.unwrap_err().get_transaction_error(), Some(err)),
            }
        }
    }

    #[tokio::test]
    async fn test_ws_notification_confirms_without_https_polling_and_cleans_up_subscription() {
        let mut rpc_server = Server::new_async().await;
        // Sends a preliminary `receivedSignature` first; client must wait for `ProcessedSignature`.
        let ws_server =
            MockWsServer::start(MockWsBehavior::ReceivedThenNotifyAfter(Duration::from_millis(50)))
                .await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let send_mock = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings { ws_fallback_poll_interval: Duration::from_secs(3), ..WsTimings::default() },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let start = tokio::time::Instant::now();
        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        assert!(start.elapsed() >= Duration::from_millis(45));
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(rpc_client.get_transport_stats().request_count, 1);
        assert_eq!(ws_server.subscriptions.load(Ordering::SeqCst), 1);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while ws_server.unsubscribes.load(Ordering::SeqCst) == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ws_server.unsubscribes.load(Ordering::SeqCst), 1);
        send_mock.assert();
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_ws_ack_stops_short_interval_http_polling() {
        let mut rpc_server = Server::new_async().await;
        let ws_server =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(150))).await;
        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let send = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));
        let no_status_polls =
            rpc_request(&mut rpc_server, "getSignatureStatuses").expect(0).create();

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(30),
                ws_fallback_poll_interval: Duration::from_secs(3),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        send.assert();
        no_status_polls.assert();
        assert_eq!(rpc_client.get_transport_stats().request_count, 1);
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_live_ws_confirms_after_transient_http_503() {
        let mut rpc_server = Server::new_async().await;
        let ws_server =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(450))).await;
        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let send = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));
        let failed_poll = mock_rpc_503(&mut rpc_server, "getSignatureStatuses", 1);

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(20),
                ws_fallback_poll_interval: Duration::from_millis(300),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        send.assert();
        failed_poll.assert();
        assert_eq!(rpc_client.get_transport_stats().request_count, 2);
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_live_ws_limits_consecutive_http_poll_failures() {
        let mut rpc_server = Server::new_async().await;
        let ws_server = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;
        let tx = test_signed_tx();
        let mocks = [
            mock_rpc(&mut rpc_server, "sendTransaction", json!(tx.get_signature().to_string())),
            mock_rpc_503(&mut rpc_server, "getSignatureStatuses", 1),
            // A successful pending poll must reset the failure count.
            mock_rpc(
                &mut rpc_server,
                "getSignatureStatuses",
                json!({"context": {"slot": 99}, "value": [null]}),
            ),
            mock_rpc(
                &mut rpc_server,
                "isBlockhashValid",
                json!({"context": {"slot": 99}, "value": true}),
            ),
            mock_rpc_503(
                &mut rpc_server,
                "getSignatureStatuses",
                MAX_CONSECUTIVE_HTTP_POLL_FAILURES,
            ),
        ];
        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(10),
                ws_fallback_poll_interval: Duration::from_millis(20),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            ws_client.send_and_confirm_transaction(&rpc_client, &tx),
        )
        .await
        .expect("HTTP poll failures should be bounded")
        .unwrap_err();
        assert!(matches!(
            err.kind(),
            ClientErrorKind::Reqwest(e) if e.status() == Some(StatusCode::SERVICE_UNAVAILABLE)
        ));
        for mock in mocks {
            mock.assert();
        }
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_silent_ws_confirmed_by_safety_net_https_poll() {
        let mut rpc_server = Server::new_async().await;
        let ws_server = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let send_mock = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));
        let status_mock = mock_rpc(
            &mut rpc_server,
            "getSignatureStatuses",
            json!({
                "context": {"slot": 100},
                "value": [{
                    "slot": 100,
                    "confirmations": 1,
                    "status": {"Ok": null},
                    "err": null,
                    "confirmationStatus": "confirmed"
                }]
            }),
        );

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(20),
                ws_fallback_poll_interval: Duration::from_millis(50),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        send_mock.assert();
        status_mock.assert();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while ws_server.unsubscribes.load(Ordering::SeqCst) == 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ws_server.unsubscribes.load(Ordering::SeqCst), 1);
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_ws_notification_propagates_transaction_error_without_https_polling() {
        let mut rpc_server = Server::new_async().await;
        let ws_server =
            MockWsServer::start(MockWsBehavior::NotifyErrorAfter(Duration::from_millis(30))).await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let send_mock = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings { ws_fallback_poll_interval: Duration::from_secs(3), ..WsTimings::default() },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let err = ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap_err();
        assert!(matches!(err.get_transaction_error(), Some(TransactionError::AccountNotFound)));
        assert_eq!(rpc_client.get_transport_stats().request_count, 1);
        send_mock.assert();
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_broken_wss_and_tls_scheme_fall_back_to_https_without_panicking() {
        let mut rpc_server = Server::new_async().await;
        // Accept TCP and drop immediately so tokio-tungstenite invokes rustls TLS setup.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_port = listener.local_addr().unwrap().port();
        let tcp_dropper = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let mocks = mock_http_send_pending_then_confirmed(&mut rpc_server, &sig);

        let (sender, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            &[format!("wss://127.0.0.1:{tls_port}")],
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(40),
                initial_backoff: Duration::from_millis(40),
                max_backoff: Duration::from_millis(100),
                ..WsTimings::default()
            },
        );
        ws_client.start();

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        assert_eq!(sender.active_endpoint_index(), 0, "broken WSS must not trip HTTP failover");
        for m in mocks {
            m.assert();
        }
        ws_client.shutdown().await;
        tcp_dropper.abort();
    }

    #[tokio::test]
    async fn test_midflight_ws_disconnect_falls_back_to_https_polling() {
        let mut rpc_server = Server::new_async().await;
        let ws_server = MockWsServer::start(MockWsBehavior::DropAfterSubscribe).await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let mocks = mock_http_send_pending_then_confirmed(&mut rpc_server, &sig);

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(50),
                initial_backoff: Duration::from_millis(30),
                max_backoff: Duration::from_millis(100),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        for m in mocks {
            m.assert();
        }
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_wedged_ws_subscribe_releases_permit_and_evicts_connection() {
        let mut rpc_server = Server::new_async().await;
        let ws_server = MockWsServer::start(MockWsBehavior::IgnoreSubscribe).await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let mocks = mock_http_send_pending_then_confirmed(&mut rpc_server, &sig);

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(30),
                ws_fallback_poll_interval: Duration::from_secs(5),
                subscribe_timeout: Duration::from_millis(80),
                initial_backoff: Duration::from_secs(5),
                max_backoff: Duration::from_secs(5),
                max_subscriptions: 1,
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap(), sig);
        for m in mocks {
            m.assert();
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while ws_client.inner.subscription_permits.available_permits() < 1
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(ws_client.inner.subscription_permits.available_permits(), 1);
        assert!(ws_client.inner.current_connection().is_none());
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_exhausted_subscription_permits_fall_back_to_http() {
        let mut rpc_server = Server::new_async().await;
        let ws_server = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;
        let tx = test_signed_tx();
        let mocks = mock_http_send_pending_then_confirmed(&mut rpc_server, tx.get_signature());
        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                max_subscriptions: 1,
                poll_interval: Duration::from_millis(30),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;
        let _permit = ws_client.inner.subscription_permits.try_acquire().unwrap();

        let sig = tokio::time::timeout(
            Duration::from_secs(1),
            ws_client.send_and_confirm_transaction(&rpc_client, &tx),
        )
        .await
        .expect("HTTP polling should not wait for a WS permit")
        .unwrap();
        assert_eq!(&sig, tx.get_signature());
        assert_eq!(ws_server.subscriptions.load(Ordering::SeqCst), 0);
        for mock in mocks {
            mock.assert();
        }
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_failover_during_send_confirms_on_backup() {
        let mut primary_rpc = Server::new_async().await;
        let mut backup_rpc = Server::new_async().await;
        let primary_ws = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;
        let tx = test_signed_tx();
        let primary_send = mock_rpc_503(&mut primary_rpc, "sendTransaction", 1);
        let backup_mocks =
            mock_http_send_pending_then_confirmed(&mut backup_rpc, tx.get_signature());

        // Only the primary has WS. Confirmation must follow the send to the HTTP backup.
        let (sender, rpc_client, ws_client) = build_clients(
            &[primary_rpc.url(), backup_rpc.url()],
            std::slice::from_ref(&primary_ws.url),
            30_000,
            WsTimings { poll_interval: Duration::from_millis(30), ..WsTimings::default() },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let sig = ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap();
        assert_eq!(&sig, tx.get_signature());
        assert_eq!(sender.active_endpoint_index(), 1);
        primary_send.assert();
        for mock in backup_mocks {
            mock.assert();
        }
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_failover_during_send_resubscribes_and_confirms_on_backup_ws() {
        let mut primary_rpc = Server::new_async().await;
        let mut backup_rpc = Server::new_async().await;
        let primary_ws = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;
        let backup_ws =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(30))).await;
        let tx = test_signed_tx();
        let sig = *tx.get_signature();

        let primary_send = mock_rpc_503(&mut primary_rpc, "sendTransaction", 1);
        let backup_send = mock_rpc(&mut backup_rpc, "sendTransaction", json!(sig.to_string()));
        // Reconciliation poll while WS rotates returns pending so confirmation must come from backup_ws.
        let _backup_pending = rpc_request(&mut backup_rpc, "getSignatureStatuses")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"jsonrpc": "2.0", "result": {"context": {"slot": 99}, "value": [null]}, "id": 1})
                    .to_string(),
            )
            .create();
        let _backup_bh = rpc_request(&mut backup_rpc, "isBlockhashValid")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"jsonrpc": "2.0", "result": {"context": {"slot": 99}, "value": true}, "id": 1})
                    .to_string(),
            )
            .create();

        let (sender, rpc_client, ws_client) = build_clients(
            &[primary_rpc.url(), backup_rpc.url()],
            &[primary_ws.url.clone(), backup_ws.url.clone()],
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(50),
                ws_fallback_poll_interval: Duration::from_secs(3),
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let confirmed = tokio::time::timeout(
            Duration::from_secs(3),
            ws_client.send_and_confirm_transaction(&rpc_client, &tx),
        )
        .await
        .expect("backup WS confirmation should not hang")
        .unwrap();
        assert_eq!(confirmed, sig);
        assert_eq!(sender.active_endpoint_index(), 1);
        assert_eq!(backup_ws.subscriptions.load(Ordering::SeqCst), 1);
        primary_send.assert();
        backup_send.assert();
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_closed_primary_ws_resubscribes_to_backup_ws_before_http_poll() {
        let mut primary_rpc = Server::new_async().await;
        let mut backup_rpc = Server::new_async().await;
        let primary_ws = MockWsServer::start(MockWsBehavior::SilentAfterSubscribe).await;
        let backup_ws =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(60))).await;

        let primary_fail = mock_rpc_503(&mut primary_rpc, "getSlot", 1);
        let backup_slot = mock_rpc(&mut backup_rpc, "getSlot", json!(7));
        // If backup WS were not subscribed before HTTP polling, a 503 status poll would fail immediately.
        let backup_status_503 = mock_rpc_503(&mut backup_rpc, "getSignatureStatuses", 1);

        let (sender, rpc_client, ws_client) = build_clients(
            &[primary_rpc.url(), backup_rpc.url()],
            &[primary_ws.url.clone(), backup_ws.url.clone()],
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(40),
                ws_fallback_poll_interval: Duration::from_secs(3),
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        // Subscribe conn_rx and create a primary-generation sub before failover occurs.
        let conn_rx = ws_client.inner.connection_tx.subscribe();
        let (closed_tx, closed_rx) = oneshot::channel();
        drop(closed_tx);
        let closed_primary_sub = SignatureSubscription {
            generation: ws_client.inner.current_connection().unwrap().generation,
            acked: Arc::new(AtomicBool::new(true)),
            notified_rx: closed_rx,
        };

        // Failover completes and backup WS is already connected when wait_for_confirmation begins.
        assert_eq!(rpc_client.get_slot().await.unwrap(), 7);
        assert_eq!(sender.active_endpoint_index(), 1);
        wait_for_connected_endpoint(&ws_client, 1).await;
        primary_fail.assert();
        backup_slot.assert();

        let sig = Signature::new_unique();
        let confirmed = tokio::time::timeout(
            Duration::from_secs(3),
            ws_client.wait_for_confirmation(
                &rpc_client,
                sig,
                Hash::new_unique(),
                Some(closed_primary_sub),
                conn_rx,
            ),
        )
        .await
        .expect("backup WS confirmation should recover from closed primary sub")
        .unwrap();
        assert_eq!(confirmed, sig);
        assert_eq!(backup_ws.subscriptions.load(Ordering::SeqCst), 1);
        backup_status_503.assert();
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_race_http_poll_races_replacement_ws_and_ignores_same_generation_retry() {
        // Hanging HTTP endpoint ensures only the replacement WS subscription can finish the race.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hanging_url = format!("http://{}", listener.local_addr().unwrap());
        let hold_http = tokio::spawn(async move {
            let mut sockets = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                sockets.push(sock);
            }
        });

        let ws_server =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(40))).await;
        let (_, rpc_client, ws_client) = build_clients(
            &[hanging_url],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings::default(),
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let current_gen = ws_client.inner.current_connection().unwrap().generation;
        let mut conn_rx = ws_client.inner.connection_tx.subscribe();
        let sig = Signature::new_unique();

        // Nonfatal subscribe failure on the same generation must not immediately resubscribe.
        assert!(ws_client
            .resubscribe_if_newer(&mut conn_rx, current_gen, sig, CommitmentConfig::confirmed())
            .is_none());
        assert_eq!(ws_server.subscriptions.load(Ordering::SeqCst), 0);

        // Older closed generation during an in-flight HTTP poll resubscribes and wins the race.
        let (closed_tx, closed_rx) = oneshot::channel();
        drop(closed_tx);
        let mut ws_sub = Some(SignatureSubscription {
            generation: current_gen - 1,
            acked: Arc::new(AtomicBool::new(true)),
            notified_rx: closed_rx,
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            ws_client.race_http_poll(
                &rpc_client,
                sig,
                &Hash::new_unique(),
                CommitmentConfig::confirmed(),
                &mut ws_sub,
                &mut conn_rx,
            ),
        )
        .await
        .expect("replacement WS should win over hanging HTTP poll");
        assert!(matches!(outcome, PollRace::Ws(Ok(s)) if s == sig));
        assert_eq!(ws_server.subscriptions.load(Ordering::SeqCst), 1);

        ws_client.shutdown().await;
        hold_http.abort();
    }

    #[tokio::test]
    async fn test_ws_rotates_to_backup_on_failover_and_returns_on_primary_recovery() {
        let mut primary_rpc = Server::new_async().await;
        let mut backup_rpc = Server::new_async().await;
        let primary_ws =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(30))).await;
        let backup_ws =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_millis(30))).await;

        let (sender, rpc_client, ws_client) = build_clients(
            &[primary_rpc.url(), backup_rpc.url()],
            &[primary_ws.url.clone(), backup_ws.url.clone()],
            120,
            WsTimings {
                poll_interval: Duration::from_secs(3),
                ws_fallback_poll_interval: Duration::from_secs(3),
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(100),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        // Primary fails -> FailoverSender rotates to backup #1 -> WS rotates to backup_ws.
        let primary_fail =
            primary_rpc.mock("POST", "/").with_status(503).expect(1).create_async().await;
        let backup_slot = mock_rpc(&mut backup_rpc, "getSlot", json!(7));

        assert_eq!(rpc_client.get_slot().await.unwrap(), 7);
        assert_eq!(sender.active_endpoint_index(), 1);
        wait_for_connected_endpoint(&ws_client, 1).await;
        primary_fail.assert_async().await;
        backup_slot.assert();

        let tx1 = test_signed_tx();
        let sig1 = *tx1.get_signature();
        let b_send = mock_rpc(&mut backup_rpc, "sendTransaction", json!(sig1.to_string()));
        let start = tokio::time::Instant::now();
        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx1).await.unwrap(), sig1);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(backup_ws.subscriptions.load(Ordering::SeqCst), 1);
        b_send.assert();

        // After cooldown, primary recovers -> WS switches back to primary_ws.
        tokio::time::sleep(Duration::from_millis(150)).await;
        let primary_slot = mock_rpc(&mut primary_rpc, "getSlot", json!(8));
        assert_eq!(rpc_client.get_slot().await.unwrap(), 8);
        assert_eq!(sender.active_endpoint_index(), 0);
        wait_for_connected_endpoint(&ws_client, 0).await;
        primary_slot.assert();

        let tx2 = test_signed_tx();
        let sig2 = *tx2.get_signature();
        let p_send = mock_rpc(&mut primary_rpc, "sendTransaction", json!(sig2.to_string()));
        let start = tokio::time::Instant::now();
        assert_eq!(ws_client.send_and_confirm_transaction(&rpc_client, &tx2).await.unwrap(), sig2);
        assert!(start.elapsed() < Duration::from_millis(500));
        assert_eq!(primary_ws.subscriptions.load(Ordering::SeqCst), 1);
        p_send.assert();
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_expired_blockhash_returns_error() {
        let mut rpc_server = Server::new_async().await;
        let ws_server =
            MockWsServer::start(MockWsBehavior::NotifyAfter(Duration::from_secs(10))).await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        let _send = mock_rpc(&mut rpc_server, "sendTransaction", json!(sig.to_string()));
        let _status = rpc_server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(
                r#""method"\s*:\s*"getSignatureStatuses""#.to_string(),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({"jsonrpc": "2.0", "result": {"context": {"slot": 100}, "value": [null]}, "id": 2})
                    .to_string(),
            )
            .create();
        let _bh = mock_rpc(
            &mut rpc_server,
            "isBlockhashValid",
            json!({"context": {"slot": 101}, "value": false}),
        );

        let (_, rpc_client, ws_client) = build_clients(
            &[rpc_server.url()],
            std::slice::from_ref(&ws_server.url),
            30_000,
            WsTimings {
                poll_interval: Duration::from_millis(30),
                ws_fallback_poll_interval: Duration::from_millis(40),
                ..WsTimings::default()
            },
        );
        ws_client.start();
        wait_for_connected_endpoint(&ws_client, 0).await;

        let err = ws_client.send_and_confirm_transaction(&rpc_client, &tx).await.unwrap_err();
        assert!(err.to_string().contains("unable to confirm transaction"));
        ws_client.shutdown().await;
    }

    #[tokio::test]
    async fn test_shutdown_before_start_prevents_supervisor_launch() {
        let sender = Arc::new(
            FailoverSender::new_with_wss(
                &["http://127.0.0.1:8899".to_string()],
                &["ws://127.0.0.1:8900".to_string()],
                fast_policy(30_000),
            )
            .unwrap(),
        );
        let ws_client = WsConfirmationClient::new(sender);
        ws_client.shutdown().await;
        ws_client.start();
        assert!(ws_client.supervisor.lock().is_none());
    }
}
