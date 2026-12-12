//! Admission is bounded per plugin before the shared router, including work in progress.
use super::AdmittedUpdate;
use std::{collections::BTreeMap, sync::Arc};
use tokio::{sync::mpsc, task::JoinHandle};

struct Worker {
    sender: mpsc::UnboundedSender<AdmittedUpdate>,
    task: JoinHandle<()>,
}
pub(super) struct Workers {
    workers: BTreeMap<String, Worker>,
    handler: Arc<dyn Fn(AdmittedUpdate) + Send + Sync>,
}
impl Workers {
    pub(super) fn new(handler: impl Fn(AdmittedUpdate) + Send + Sync + 'static) -> Self {
        Self {
            workers: BTreeMap::new(),
            handler: Arc::new(handler),
        }
    }

    pub(super) fn dispatch(&mut self, mut value: AdmittedUpdate) {
        loop {
            let key = value.plugin_id.clone();
            let worker = self.workers.entry(key.clone()).or_insert_with(|| {
                let (sender, mut receiver) = mpsc::unbounded_channel();
                let handler = self.handler.clone();
                let task = tokio::spawn(async move {
                    while let Some(first) = receiver.recv().await {
                        let mut batch = vec![first];
                        while batch.len() < 32 {
                            match receiver.try_recv() {
                                Ok(next) => batch.push(next),
                                Err(_) => break,
                            }
                        }
                        let handler = handler.clone();
                        if let Err(error) = tokio::task::spawn_blocking(move || {
                            for value in batch {
                                handler(value);
                            }
                        })
                        .await
                        {
                            eprintln!("Provider update handler failed: {error}");
                        }
                    }
                });
                Worker { sender, task }
            });
            match worker.sender.send(value) {
                Ok(()) => return,
                Err(error) => {
                    value = error.0;
                    self.workers.remove(&key);
                }
            }
        }
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        for worker in self.workers.values() {
            worker.task.abort();
        }
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_provider_commits_preserve_replay_and_live_cursor_order() {
        let bus = Arc::new(GatewayEventBus::new(1024));
        let mut subscription = bus.subscribe(Some(&event_cursor(0))).unwrap();
        let mut writers = Vec::new();
        for source in 0..8 {
            let bus = bus.clone();
            writers.push(tokio::task::spawn_blocking(move||{
                for index in 0..100 {
                    let event=serde_json::from_value(serde_json::json!({"jsonrpc":"2.0","method":"turn.outputDelta","params":{"eventCursor":"event-0","payload":{
                        "turn":{"providerId":source.to_string(),"nativeResourceId":"t"},"conversation":{"providerId":source.to_string(),"nativeResourceId":"c"},
                        "itemId":"i","contentId":"text","kind":"text","delta":index.to_string()
                    }}})).unwrap();bus.publish(event).unwrap();
                }
            }));
        }
        for writer in writers {
            writer.await.unwrap();
        }
        for sequence in 1..=800 {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(1), subscription.next_event())
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(protocol_event_sequence(&event).unwrap(), sequence);
        }
        let replay = bus.replay(Some(&event_cursor(0))).unwrap();
        assert_eq!(replay.len(), 800);
        for (i, event) in replay.iter().enumerate() {
            assert_eq!(protocol_event_sequence(event).unwrap(), i as u64 + 1);
        }
    }
}
