use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{Message, Result},
    WebSocketStream,
};

#[derive(Clone, Copy)]
pub enum MockWsBehavior {
    NotifyAfter(Duration),
    ReceivedThenNotifyAfter(Duration),
    NotifyErrorAfter(Duration),
    SilentAfterSubscribe,
    DropAfterSubscribe,
    IgnoreSubscribe,
}

/// Local WebSocket server for Solana signature subscriptions.
pub struct MockWsServer {
    pub url: String,
    pub subscriptions: Arc<AtomicUsize>,
    pub unsubscribes: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for MockWsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockWsServer {
    pub async fn start(behavior: MockWsBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let subscriptions = Arc::new(AtomicUsize::new(0));
        let unsubscribes = Arc::new(AtomicUsize::new(0));
        let (subs, unsubs) = (Arc::clone(&subscriptions), Arc::clone(&unsubscribes));

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(handle_connection(
                    stream,
                    behavior,
                    Arc::clone(&subs),
                    Arc::clone(&unsubs),
                ));
            }
        });

        Self { url: format!("ws://{addr}"), subscriptions, unsubscribes, task }
    }
}

async fn handle_connection(
    stream: TcpStream,
    behavior: MockWsBehavior,
    subscriptions: Arc<AtomicUsize>,
    unsubscribes: Arc<AtomicUsize>,
) -> Result<()> {
    let mut ws = accept_async(stream).await?;
    let mut next_sub_id = 1;
    while let Some(Ok(Message::Text(text))) = ws.next().await {
        let Ok(req) = serde_json::from_str::<Value>(&text) else { continue };
        let id = req.get("id").and_then(Value::as_u64).unwrap_or(1);
        match req.get("method").and_then(Value::as_str) {
            Some("signatureSubscribe") => {
                subscriptions.fetch_add(1, Ordering::SeqCst);
                let sid = next_sub_id;
                next_sub_id += 1;
                if !matches!(behavior, MockWsBehavior::IgnoreSubscribe) {
                    let reply = json!({"jsonrpc": "2.0", "result": sid, "id": id});
                    ws.send(Message::Text(reply.to_string().into())).await?;
                }

                let (delay, value) = match behavior {
                    MockWsBehavior::NotifyAfter(delay) => (delay, json!({"err": null})),
                    MockWsBehavior::ReceivedThenNotifyAfter(delay) => {
                        send_notification(&mut ws, sid, 99, json!("receivedSignature")).await?;
                        (delay, json!({"err": null}))
                    }
                    MockWsBehavior::NotifyErrorAfter(delay) => {
                        (delay, json!({"err": "AccountNotFound"}))
                    }
                    MockWsBehavior::SilentAfterSubscribe | MockWsBehavior::IgnoreSubscribe => {
                        continue
                    }
                    MockWsBehavior::DropAfterSubscribe => break,
                };
                tokio::time::sleep(delay).await;
                send_notification(&mut ws, sid, 100, value).await?;
            }
            Some("signatureUnsubscribe") => {
                unsubscribes.fetch_add(1, Ordering::SeqCst);
                let reply = json!({"jsonrpc": "2.0", "result": true, "id": id});
                ws.send(Message::Text(reply.to_string().into())).await?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn send_notification(
    ws: &mut WebSocketStream<TcpStream>,
    subscription: u64,
    slot: u64,
    value: Value,
) -> Result<()> {
    let notification = json!({
        "jsonrpc": "2.0",
        "method": "signatureNotification",
        "params": {
            "result": {"context": {"slot": slot}, "value": value},
            "subscription": subscription
        }
    });
    ws.send(Message::Text(notification.to_string().into())).await
}
