pub mod pubsub;
pub mod webhook;

use std::collections::HashMap;
use std::sync::Arc;

use bifrost_sync::{InvalidationSink, SinkPush, WatchEvent};
use bifrost_types::{AccountId, HintPayload, InvalidationHint, PushSource};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Hand one invalidation to the engine's sink and report a non-accepted outcome.
///
/// Invalidations enter the engine's bounded pending state and coalesce; only
/// control directives can be refused, so `Refused` is not expected here. A
/// wake-up that is not accepted is still lost, so it is logged rather than
/// dropped silently.
pub fn push_invalidation(
    sink: &dyn InvalidationSink,
    account_id: &str,
    source: PushSource,
    payload: HintPayload,
) {
    let outcome = sink.push(
        AccountId(account_id.to_string()),
        WatchEvent::Invalidated {
            hint: InvalidationHint { source, payload },
        },
    );
    match outcome {
        SinkPush::Accepted => {}
        SinkPush::Refused(_) => {
            log::warn!("engine refused invalidation for {account_id}");
        }
        SinkPush::NotAttached => {
            log::warn!("invalidation for unattached account {account_id}");
        }
        other => {
            log::warn!("unrecognized sink outcome for {account_id}: {other:?}");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoutingKey {
    GmailEmail(String),
    GraphResource(String),
}

#[derive(Debug, Clone, Default)]
pub struct PushIngressConfig {
    pub gmail_pubsub_subscription: Option<String>,
    pub graph_loopback_addr: Option<String>,
    pub graph_notification_url: Option<String>,
    pub gmail_pubsub_topic: Option<String>,
    pub gmail_pubsub_mock_endpoint: Option<String>,
}

impl PushIngressConfig {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            gmail_pubsub_subscription: std::env::var("RATATOSKR_GMAIL_PUBSUB_SUBSCRIPTION").ok(),
            graph_loopback_addr: std::env::var("RATATOSKR_GRAPH_PUSH_LOOPBACK").ok(),
            graph_notification_url: std::env::var("RATATOSKR_GRAPH_PUSH_NOTIFICATION_URL").ok(),
            gmail_pubsub_topic: std::env::var("RATATOSKR_GMAIL_PUBSUB_TOPIC").ok(),
            gmail_pubsub_mock_endpoint: std::env::var("RATATOSKR_GMAIL_PUBSUB_MOCK_ENDPOINT").ok(),
        }
    }
}

pub struct PushIngress {
    sink: Arc<dyn InvalidationSink>,
    routing: Mutex<HashMap<RoutingKey, String>>,
    config: PushIngressConfig,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    cancel: CancellationToken,
}

impl PushIngress {
    #[must_use]
    pub fn new(sink: Arc<dyn InvalidationSink>, config: PushIngressConfig) -> Arc<Self> {
        Arc::new(Self {
            sink,
            routing: Mutex::new(HashMap::new()),
            config,
            tasks: Mutex::new(Vec::new()),
            cancel: CancellationToken::new(),
        })
    }

    pub async fn spawn(self: &Arc<Self>) {
        if let Some(addr) = self.config.graph_loopback_addr.clone() {
            let ingress = Arc::clone(self);
            self.tasks.lock().await.push(tokio::spawn(async move {
                webhook::run_loopback_listener(ingress, addr).await;
            }));
        }
        if self.config.gmail_pubsub_subscription.is_some()
            || self.config.gmail_pubsub_mock_endpoint.is_some()
        {
            let ingress = Arc::clone(self);
            self.tasks.lock().await.push(tokio::spawn(async move {
                pubsub::run_pull_subscriber(ingress).await;
            }));
        }
    }

    pub async fn shutdown(&self) {
        self.cancel.cancel();
        let tasks = std::mem::take(&mut *self.tasks.lock().await);
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
    }

    pub async fn register(&self, key: RoutingKey, account_id: String) {
        self.routing.lock().await.insert(key, account_id);
    }

    pub async fn unregister_account(&self, account_id: &str) {
        self.routing
            .lock()
            .await
            .retain(|_, routed| routed != account_id);
    }

    pub async fn route(&self, key: &RoutingKey) -> Option<String> {
        let routing = self.routing.lock().await;
        if let Some(account_id) = routing.get(key) {
            return Some(account_id.clone());
        }
        // Only Graph resources fall back to prefix matching; any other key
        // type already missed the exact-match lookup above.
        let RoutingKey::GraphResource(resource) = key else {
            return None;
        };
        let resource = resource.trim_start_matches('/');
        routing.iter().find_map(|(candidate, account_id)| {
            let RoutingKey::GraphResource(prefix) = candidate else {
                return None;
            };
            let prefix = prefix.trim_start_matches('/');
            resource.starts_with(prefix).then(|| account_id.clone())
        })
    }

    pub fn on_validated(&self, account_id: &str, source: PushSource, payload: HintPayload) {
        push_invalidation(self.sink.as_ref(), account_id, source, payload);
    }

    #[must_use]
    pub fn config(&self) -> &PushIngressConfig {
        &self.config
    }

    #[must_use]
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use bifrost_sync::WatchEvent;
    use bifrost_types::AccountId;

    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        events: StdMutex<Vec<(AccountId, WatchEvent)>>,
    }

    impl InvalidationSink for RecordingSink {
        fn push_attributed(
            &self,
            account: AccountId,
            _revision: bifrost_sync::TopologyRevision,
            event: WatchEvent,
        ) -> SinkPush {
            self.push(account, event)
        }

        fn push(&self, account: AccountId, event: WatchEvent) -> SinkPush {
            self.events
                .lock()
                .expect("events mutex poisoned")
                .push((account, event));
            SinkPush::Accepted
        }
    }

    impl RecordingSink {
        fn len(&self) -> usize {
            self.events.lock().expect("events mutex poisoned").len()
        }

        fn last_account(&self) -> Option<String> {
            self.events
                .lock()
                .expect("events mutex poisoned")
                .last()
                .map(|(account, _)| account.0.clone())
        }
    }

    #[tokio::test]
    async fn gmail_pubsub_routes_valid_harness_envelope() {
        let sink = Arc::new(RecordingSink::default());
        let ingress = PushIngress::new(
            Arc::clone(&sink) as Arc<dyn InvalidationSink>,
            PushIngressConfig::default(),
        );
        ingress
            .register(
                RoutingKey::GmailEmail("user@example.com".to_string()),
                "acct-gmail".to_string(),
            )
            .await;

        super::pubsub::handle_harness_message(
            &ingress,
            br#"{"emailAddress":"user@example.com","historyId":"42"}"#,
        )
        .await
        .expect("valid Gmail Pub/Sub harness envelope");

        assert_eq!(sink.len(), 1);
        assert_eq!(sink.last_account().as_deref(), Some("acct-gmail"));
    }

    #[tokio::test]
    async fn graph_webhook_routes_by_resource_prefix() {
        let sink = Arc::new(RecordingSink::default());
        let ingress = PushIngress::new(
            Arc::clone(&sink) as Arc<dyn InvalidationSink>,
            PushIngressConfig::default(),
        );
        ingress
            .register(
                RoutingKey::GraphResource("me/messages".to_string()),
                "acct-graph".to_string(),
            )
            .await;

        super::webhook::handle_notification(
            &ingress,
            br#"{"value":[{"resource":"me/messages/AAMkAGI2","clientState":"opaque"}]}"#,
        )
        .await
        .expect("valid Graph webhook envelope");

        assert_eq!(sink.len(), 1);
        assert_eq!(sink.last_account().as_deref(), Some("acct-graph"));
    }

    #[tokio::test]
    async fn malformed_ingress_payloads_are_dropped() {
        let sink = Arc::new(RecordingSink::default());
        let ingress = PushIngress::new(
            Arc::clone(&sink) as Arc<dyn InvalidationSink>,
            PushIngressConfig::default(),
        );

        let gmail = super::pubsub::handle_harness_message(&ingress, b"not json").await;
        let graph = super::webhook::handle_notification(&ingress, b"not json").await;

        assert!(gmail.is_err());
        assert!(graph.is_err());
        assert_eq!(sink.len(), 0);
    }
}
