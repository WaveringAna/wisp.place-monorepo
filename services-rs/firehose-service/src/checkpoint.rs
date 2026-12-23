//! Periodic cursor checkpoints, serialized so that shutdown can take a stable final one.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use wisp_relay::CursorStore;

use crate::service::Intake;

#[derive(Clone)]
pub struct Checkpointer {
    intake: Arc<dyn Intake>,
    cursors: Arc<dyn CursorStore>,
    saving: Arc<tokio::sync::Mutex<()>>,
    timer: Arc<Mutex<CancellationToken>>,
}

impl Checkpointer {
    pub fn new(intake: Arc<dyn Intake>, cursors: Arc<dyn CursorStore>) -> Self {
        Self {
            intake,
            cursors,
            saving: Arc::default(),
            timer: Arc::default(),
        }
    }

    /// Saves the newest resumable cursor. True when there is nothing left to save.
    pub async fn save(&self) -> bool {
        let _saving = self.saving.lock().await;
        let Some((service, cursor)) = self.intake.checkpoint() else {
            return true;
        };
        self.cursors.save(service, cursor).await
    }

    /// Saves every `interval`, replacing an earlier timer.
    pub fn start(&self, interval: Duration) {
        let stop = CancellationToken::new();
        self.replace_timer(stop.clone());
        let checkpointer = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = sleep(interval) => {}
                }
                checkpointer.save().await;
            }
        });
    }

    /// Ends periodic saves after any that is in flight.
    pub async fn stop(&self) {
        self.replace_timer(CancellationToken::new());
        drop(self.saving.lock().await);
    }

    fn replace_timer(&self, next: CancellationToken) {
        let mut timer = self.timer.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut *timer, next).cancel();
    }
}
