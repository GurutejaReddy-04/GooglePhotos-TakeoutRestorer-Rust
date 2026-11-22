use crate::view_models::{ProcessingSnapshot, ProcessingViewModelBuilder, SnapshotPolicy};
use crate::watch;
use core::events::AppEvent;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::Instant;

/// Background worker that consumes raw `AppEvent`s from the Core Engine,
/// applies them to a `ProcessingViewModelBuilder`, and publishes
/// `ProcessingSnapshot`s according to the specified `SnapshotPolicy`.
pub struct ViewModelUpdater {
    // We only expose a handle to optionally join the thread
    // The actual state is pushed to the `watch::Receiver`.
}

impl ViewModelUpdater {
    pub fn spawn(
        event_rx: Receiver<AppEvent>,
        policy: SnapshotPolicy,
    ) -> watch::Receiver<ProcessingSnapshot> {
        let (tx, rx) = watch::channel(ProcessingSnapshot::default());

        thread::spawn(move || {
            let mut builder = ProcessingViewModelBuilder::new();
            let mut last_publish = Instant::now();

            loop {
                let timeout = std::time::Duration::from_millis(250);
                match event_rx.recv_timeout(timeout) {
                    Ok(event) => {
                        let is_terminal = matches!(
                            event,
                            AppEvent::RunCompleted { .. }
                                | AppEvent::CancellationAcknowledged
                                | AppEvent::Error { fatal: true, .. }
                        );
                        let is_phase_change =
                            matches!(event, AppEvent::ProcessingPhaseStarted { .. });
                        let is_ui_state_change = matches!(
                            event,
                            AppEvent::ConfigChanged(_)
                                | AppEvent::RecentRunsLoaded(_)
                                | AppEvent::DestinationValidated(_)
                                | AppEvent::ResultsFilterChanged { .. }
                                | AppEvent::StateReset
                        );

                        builder.apply_event(event);

                        let should_publish = match policy {
                            SnapshotPolicy::Immediate => true,
                            SnapshotPolicy::Debounced(duration) => {
                                is_terminal
                                    || is_phase_change
                                    || is_ui_state_change
                                    || last_publish.elapsed() >= duration
                            }
                            SnapshotPolicy::Manual => is_terminal,
                        };

                        if should_publish {
                            let snapshot = builder.build_snapshot();
                            tx.send(snapshot);
                            last_publish = Instant::now();
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if builder.is_processing && last_publish.elapsed() >= timeout {
                            let snapshot = builder.build_snapshot();
                            tx.send(snapshot);
                            last_publish = Instant::now();
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        break;
                    }
                }
            }
        });

        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn updater_publishes_state_reset_and_fatal_error_immediately() {
        let (tx, rx) = mpsc::channel();
        let snapshot_rx =
            ViewModelUpdater::spawn(rx, SnapshotPolicy::Debounced(Duration::from_secs(60)));

        tx.send(AppEvent::Error {
            file_id: None,
            fatal: true,
            message: "Disk full".to_string(),
        })
        .unwrap();

        let snap = snapshot_rx.wait_changed().unwrap();
        assert!(snap.is_finished);
        assert_eq!(snap.terminal_state, "failed");
        assert_eq!(snap.fatal_error_message, "Disk full");

        tx.send(AppEvent::StateReset).unwrap();
        let reset_snap = snapshot_rx.wait_changed().unwrap();
        assert!(!reset_snap.is_finished);
        assert_eq!(reset_snap.terminal_state, "idle");
        assert!(reset_snap.fatal_error_message.is_empty());
    }
}
