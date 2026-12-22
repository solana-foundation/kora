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
    signature::Signature,
    transaction::{TransactionError, VersionedTransaction},
};
use tokio::{
    sync::{oneshot, watch, Notify, Semaphore},
    task::JoinHandle,
};

use crate::sanitize_error;

use super::failover::FailoverSender;

const MAX_CONCURRENT_SUBSCRIPTIONS: usize = 256;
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

        let mut conn_rx = self.inner.connection_tx.subscribe();
        conn_rx.borrow_and_update();

        // Subscribe before sending so fast confirmations are not missed; runs detached so it
        // never blocks HTTPS sendTransaction.
        let initial_endpoint = self.inner.failover.active_endpoint_index();
        let mut ws_sub = transaction
            .signatures
            .first()
            .copied()
            .and_then(|sig| self.subscribe_signature(sig, commitment, initial_endpoint));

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

        let current_endpoint = self.inner.failover.active_endpoint_index();
        if ws_sub.as_ref().is_none_or(|sub| sub.endpoint_index != current_endpoint) {
            drop(ws_sub.take());
            ws_sub = self.subscribe_signature(signature, commitment, current_endpoint);
        }

        let mut watch_conn = true;

        // When WSS is already subscribed, wait for `signatureNotification` first instead of
        // polling HTTPS right after `sendTransaction`; only check HTTPS on a slow safety-net
        // cadence once acknowledged (for expired blockhashes / silent WS drops), or at 500 ms
        // while awaiting subscribe ack / when WSS is unavailable or disconnects.
        let mut check_now = ws_sub.is_none();
        loop {
            if !check_now {
                let wait_started = tokio::time::Instant::now();
                let mut using_ws_interval =
                    ws_sub.as_ref().is_some_and(SignatureSubscription::is_acked);
                let wait_duration = if using_ws_interval {
                    self.inner.timings.ws_fallback_poll_interval
                } else {
                    self.inner.timings.poll_interval
                };
                let timer = tokio::time::sleep(wait_duration);
                tokio::pin!(timer);

                loop {
                    tokio::select! {
                        biased;
                        res = wait_ws(&mut ws_sub), if ws_sub.is_some() => {
                            let sub_endpoint = ws_sub.take().map(|s| s.endpoint_index);
                            if sub_endpoint == Some(self.inner.failover.active_endpoint_index()) {
                                match res {
                                    Ok(Ok(())) => return Ok(signature),
                                    Ok(Err(tx_err)) => return Err(tx_err.into()),
                                    Err(_) => break,
                                }
                            } else {
                                // Endpoint rotated while notification was in flight: reconcile via HTTPS.
                                break;
                            }
                        }
                        changed = conn_rx.changed(), if watch_conn => {
                            match changed {
                                Ok(()) => {
                                    let next_conn = conn_rx.borrow_and_update().clone();
                                    if let Some(conn) = next_conn {
                                        let active_idx = self.inner.failover.active_endpoint_index();
                                        let needs_resub = conn.endpoint_index == active_idx
                                            && ws_sub.as_ref().is_none_or(|sub| {
                                                sub.generation != conn.generation
                                            });
                                        if needs_resub {
                                            let had_sub = ws_sub.take().is_some();
                                            ws_sub = self.subscribe_signature(
                                                signature,
                                                commitment,
                                                active_idx,
                                            );
                                            if had_sub {
                                                // Reconcile once over HTTPS in case the tx landed
                                                // during a coalesced disconnect/reconnect gap.
                                                break;
                                            }
                                        }
                                    } else if ws_sub.is_some() {
                                        ws_sub = None;
                                        break;
                                    }
                                }
                                Err(_) => watch_conn = false,
                            }
                        }
                        _ = &mut timer => {
                            // If `signatureSubscribe` acknowledged after we started waiting on the
                            // shorter 500 ms timer, extend to the 2 s safety-net deadline instead
                            // of polling HTTPS early.
                            if !using_ws_interval
                                && ws_sub.as_ref().is_some_and(SignatureSubscription::is_acked)
                            {
                                using_ws_interval = true;
                                let ws_deadline =
                                    wait_started + self.inner.timings.ws_fallback_poll_interval;
                                if ws_deadline > tokio::time::Instant::now() {
                                    timer.as_mut().reset(ws_deadline);
                                    continue;
                                }
                            }
                            break;
                        }
                    }
                }
            }
            check_now = false;

            // Race the HTTPS check against an arriving WSS notification so a slow/failing
            // safety-net poll cannot delay or override a valid WSS confirmation.
            let http_check = poll_http_once(rpc_client, &signature, &latest_blockhash, commitment);
            tokio::pin!(http_check);
            loop {
                tokio::select! {
                    biased;
                    res = wait_ws(&mut ws_sub), if ws_sub.is_some() => {
                        let sub_endpoint = ws_sub.take().map(|s| s.endpoint_index);
                        if sub_endpoint == Some(self.inner.failover.active_endpoint_index()) {
                            match res {
                                Ok(Ok(())) => return Ok(signature),
                                Ok(Err(tx_err)) => return Err(tx_err.into()),
                                Err(_) => {}
                            }
                        }
                    }
                    http_res = &mut http_check => {
                        if let Some(result) = http_res? {
                            return result;
                        }
                        break;
                    }
                }
            }
        }
    }

    fn subscribe_signature(
        &self,
        signature: Signature,
        commitment: CommitmentConfig,
        expected_endpoint: usize,
    ) -> Option<SignatureSubscription> {
        let active = self.inner.current_connection()?;
        if active.endpoint_index != expected_endpoint {
            return None;
        }
        let permit = Arc::clone(&self.inner.subscription_permits).try_acquire_owned().ok()?;
        let endpoint_index = active.endpoint_index;
        let generation = active.generation;
        let client = active.client;
        let inner = Arc::clone(&self.inner);
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();

        let (notified_tx, notified_rx) = oneshot::channel();
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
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

            if !matches!(cancel_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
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
                    _ = &mut cancel_rx => {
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

        Some(SignatureSubscription {
            endpoint_index,
            generation,
            acked,
            notified_rx,
            cancel_tx: Some(cancel_tx),
        })
    }
}

impl Drop for WsConfirmationClient {
    fn drop(&mut self) {
        self.inner.shutdown_tx.send_replace(true);
        self.inner.set_connection(None);
    }
}

struct SignatureSubscription {
    endpoint_index: usize,
    generation: u64,
    acked: Arc<AtomicBool>,
    notified_rx: oneshot::Receiver<Result<(), TransactionError>>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

impl SignatureSubscription {
    fn is_acked(&self) -> bool {
        self.acked.load(Ordering::Acquire)
    }
}

impl Drop for SignatureSubscription {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn poll_http_once(
    rpc_client: &RpcClient,
    signature: &Signature,
    latest_blockhash: &solana_sdk::hash::Hash,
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

async fn wait_ws(
    sub: &mut Option<SignatureSubscription>,
) -> Result<Result<(), TransactionError>, oneshot::error::RecvError> {
    match sub.as_mut() {
        Some(sub) => (&mut sub.notified_rx).await,
        None => std::future::pending().await,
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
            inner.set_connection(None);
            backoff = inner.timings.initial_backoff;
            last_endpoint = Some(endpoint_index);
        }

        let Some(wss_url) = inner.failover.wss_url_for(endpoint_index).cloned() else {
            inner.set_connection(None);
            tokio::select! {
                changed = active_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = wait_shutdown(&mut shutdown_rx) => break,
            }
            continue;
        };

        let redacted =
            inner.failover.redacted_wss_url_for(endpoint_index).unwrap_or("<unknown>").to_string();

        let connect_result = tokio::select! {
            res = tokio::time::timeout(
                inner.timings.connect_timeout,
                PubsubClient::new(wss_url.as_str()),
            ) => Some(res),
            changed = active_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                None
            }
            _ = wait_shutdown(&mut shutdown_rx) => break,
        };

        let Some(connect_result) = connect_result else {
            continue;
        };

        match connect_result {
            Ok(Ok(client)) => {
                let connected_at = tokio::time::Instant::now();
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
                        changed = active_rx.changed() => {
                            if changed.is_err() {
                                inner.set_connection(None);
                                return;
                            }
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
            }
            failure => {
                let wait = jittered_backoff(backoff);
                match failure {
                    Ok(Err(e)) => log::warn!(
                        "Failed to connect Solana WSS endpoint #{endpoint_index} ({redacted}): {}; retrying in {:?} (HTTP polling fallback active)",
                        sanitize_error!(e),
                        wait
                    ),
                    Err(_) => log::warn!(
                        "Timed out connecting Solana WSS endpoint #{endpoint_index} ({redacted}); retrying in {:?} (HTTP polling fallback active)",
                        wait
                    ),
                    Ok(Ok(_)) => unreachable!(),
                }
                if sleep_or_interrupt(wait, &mut active_rx, &mut shutdown_rx).await {
                    break;
                }
                backoff = (backoff * 2).min(inner.timings.max_backoff);
            }
        }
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
        changed = active_rx.changed() => changed.is_err(),
        _ = wait_shutdown(shutdown_rx) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::failover::{FailoverPolicy, SharedFailoverSender};
    use futures_util::SinkExt;
    use mockito::Server;
    use serde_json::{json, Value};
    use solana_rpc_client::rpc_client::RpcClientConfig;
    use solana_sdk::{
        hash::Hash,
        signature::Keypair,
        signer::Signer,
        transaction::{Transaction, VersionedTransaction},
    };
    use solana_system_interface::instruction::transfer;
    use std::sync::atomic::AtomicUsize;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    #[derive(Clone, Copy)]
    enum MockWsBehavior {
        NotifyAfter(Duration),
        ReceivedThenNotifyAfter(Duration),
        NotifyErrorAfter(Duration),
        SilentAfterSubscribe,
        DropAfterSubscribe,
        IgnoreSubscribe,
    }

    struct MockWsServer {
        url: String,
        subscriptions: Arc<AtomicUsize>,
        unsubscribes: Arc<AtomicUsize>,
        task: JoinHandle<()>,
    }

    impl Drop for MockWsServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl MockWsServer {
        async fn start(behavior: MockWsBehavior) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let subscriptions = Arc::new(AtomicUsize::new(0));
            let unsubscribes = Arc::new(AtomicUsize::new(0));
            let (subs, unsubs) = (Arc::clone(&subscriptions), Arc::clone(&unsubscribes));

            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (subs, unsubs) = (Arc::clone(&subs), Arc::clone(&unsubs));
                    tokio::spawn(async move {
                        let Ok(mut ws) = accept_async(stream).await else { return };
                        let mut next_sub_id: u64 = 1;
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            let Ok(req) = serde_json::from_str::<Value>(&text) else { continue };
                            let id = req.get("id").and_then(Value::as_u64).unwrap_or(1);
                            match req.get("method").and_then(Value::as_str).unwrap_or("") {
                                "signatureSubscribe" => {
                                    let sid = next_sub_id;
                                    next_sub_id += 1;
                                    subs.fetch_add(1, Ordering::SeqCst);
                                    if matches!(behavior, MockWsBehavior::IgnoreSubscribe) {
                                        continue;
                                    }
                                    let reply = json!({"jsonrpc": "2.0", "result": sid, "id": id});
                                    if ws
                                        .send(Message::Text(reply.to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                    match behavior {
                                        MockWsBehavior::NotifyAfter(delay) => {
                                            tokio::time::sleep(delay).await;
                                            let notif = json!({
                                                "jsonrpc": "2.0",
                                                "method": "signatureNotification",
                                                "params": {
                                                    "result": {"context": {"slot": 100}, "value": {"err": null}},
                                                    "subscription": sid
                                                }
                                            });
                                            if ws
                                                .send(Message::Text(notif.to_string().into()))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        MockWsBehavior::ReceivedThenNotifyAfter(delay) => {
                                            let received = json!({
                                                "jsonrpc": "2.0",
                                                "method": "signatureNotification",
                                                "params": {
                                                    "result": {"context": {"slot": 99}, "value": "receivedSignature"},
                                                    "subscription": sid
                                                }
                                            });
                                            if ws
                                                .send(Message::Text(received.to_string().into()))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                            tokio::time::sleep(delay).await;
                                            let notif = json!({
                                                "jsonrpc": "2.0",
                                                "method": "signatureNotification",
                                                "params": {
                                                    "result": {"context": {"slot": 100}, "value": {"err": null}},
                                                    "subscription": sid
                                                }
                                            });
                                            if ws
                                                .send(Message::Text(notif.to_string().into()))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        MockWsBehavior::NotifyErrorAfter(delay) => {
                                            tokio::time::sleep(delay).await;
                                            let notif = json!({
                                                "jsonrpc": "2.0",
                                                "method": "signatureNotification",
                                                "params": {
                                                    "result": {"context": {"slot": 100}, "value": {"err": "AccountNotFound"}},
                                                    "subscription": sid
                                                }
                                            });
                                            if ws
                                                .send(Message::Text(notif.to_string().into()))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        MockWsBehavior::SilentAfterSubscribe => {}
                                        MockWsBehavior::DropAfterSubscribe => break,
                                        MockWsBehavior::IgnoreSubscribe => unreachable!(),
                                    }
                                }
                                "signatureUnsubscribe" => {
                                    unsubs.fetch_add(1, Ordering::SeqCst);
                                    let reply = json!({"jsonrpc": "2.0", "result": true, "id": id});
                                    let _ = ws.send(Message::Text(reply.to_string().into())).await;
                                }
                                _ => {}
                            }
                        }
                    });
                }
            });

            Self { url: format!("ws://{addr}"), subscriptions, unsubscribes, task }
        }
    }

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

    fn mock_rpc(server: &mut Server, method: &str, result: Value) -> mockito::Mock {
        server
            .mock("POST", "/")
            .match_body(mockito::Matcher::Regex(format!(r#""method"\s*:\s*"{method}""#)))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json!({"jsonrpc": "2.0", "result": result, "id": 1}).to_string())
            .expect(1)
            .create()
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

    #[tokio::test]
    async fn test_ws_notification_confirms_without_https_polling_and_cleans_up_subscription() {
        let mut rpc_server = Server::new_async().await;
        // Sends a preliminary `receivedSignature` first; client must wait for `ProcessedSignature`.
        let ws_server =
            MockWsServer::start(MockWsBehavior::ReceivedThenNotifyAfter(Duration::from_millis(50)))
                .await;

        let tx = test_signed_tx();
        let sig = *tx.get_signature();
        // Only mock `sendTransaction`; any HTTPS confirmation poll fails this test.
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
