use lixun_sources::source::SourceContext;
use std::sync::Arc;
use tokio::task::JoinHandle;

use crate::registry::{SourceInstance, SourceRegistry};
use crate::writer_sink::WriterSink;

pub fn spawn_all(registry: &SourceRegistry, sink: Arc<WriterSink>) -> Vec<JoinHandle<()>> {
    let mut handles = Vec::new();
    for inst in &registry.instances {
        if let Some(interval) = inst.source.tick_interval() {
            let inst_clone = inst.clone();
            let sink_clone = sink.clone();
            handles.push(tokio::spawn(async move {
                run_one(inst_clone, interval, sink_clone).await
            }));
        }
    }
    handles
}

async fn run_one(inst: SourceInstance, interval: std::time::Duration, sink: Arc<WriterSink>) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        if !inst.source.automatic_sync_available() {
            inst.activity
                .note_error("Source data unavailable. Scheduled synchronization skipped.");
            continue;
        }
        let current = inst.clone();
        let writer = sink.clone();
        let result = inst
            .activity
            .track(async {
                tokio::task::spawn_blocking(move || {
                    let ctx = SourceContext {
                        instance_id: &current.instance_id,
                        state_dir: &current.state_dir,
                    };
                    current.source.on_tick(&ctx, writer.as_ref())
                })
                .await??;
                sink.wait_for_document().await
            })
            .await;
        if let Err(e) = result {
            tracing::warn!(
                "tick for source {} (instance {}) failed: {}",
                inst.source.kind(),
                inst.instance_id,
                e
            );
        }
    }
}
