//! Broadcast event bus for piping progress telemetry and state changes across worker threads.

use crate::state_db::FileStatus;
use std::sync::{mpsc, RwLock};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    ProcessingPhaseStarted {
        name: String,
        total_files: Option<u64>,
    },
    FileProcessed {
        file_id: i64,
        status: FileStatus,
        bytes_written: u64,
    },
    Warning {
        message: String,
    },
    Error {
        file_id: Option<i64>,
        fatal: bool,
        message: String,
    },
    ProgressStats {
        completed: u64,
        total: u64,
        eta_seconds: Option<u64>,
        speed_bps: u64,
    },
    RecentRunsLoaded(Vec<crate::state_db::RecentRun>),
    ConfigChanged(crate::config::Config),
    DestinationValidated(crate::validation::DestinationValidationResult),
    CancellationAcknowledged,
    ExifToolDownloadProgress {
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    RunCompleted {
        results: Vec<crate::state_db::MediaFile>,
    },
    ResultsFilterChanged {
        search: String,
        status_filter: String,
    },
    StateReset,
}

impl AppEvent {
    /// Returns true for lifecycle and UI-state control events that must not be
    /// silently dropped when a subscriber's telemetry buffer is temporarily full.
    pub fn is_critical(&self) -> bool {
        matches!(
            self,
            AppEvent::RunCompleted { .. }
                | AppEvent::CancellationAcknowledged
                | AppEvent::Error { fatal: true, .. }
                | AppEvent::StateReset
                | AppEvent::ProcessingPhaseStarted { .. }
                | AppEvent::ConfigChanged(_)
                | AppEvent::RecentRunsLoaded(_)
                | AppEvent::DestinationValidated(_)
                | AppEvent::ResultsFilterChanged { .. }
        )
    }
}

pub trait EventPublisher: Send + Sync {
    fn publish(&self, event: AppEvent);
}

pub trait EventSubscriber: Send {
    fn try_recv(&self) -> Result<AppEvent, mpsc::TryRecvError>;
    fn recv_timeout(&self, timeout: Duration) -> Result<AppEvent, mpsc::RecvTimeoutError>;
}

/// A fan-out broadcaster that sends events to multiple subscribers.
pub struct Broadcaster {
    senders: RwLock<Vec<mpsc::SyncSender<AppEvent>>>,
}

impl Broadcaster {
    pub fn new() -> Self {
        Self {
            senders: RwLock::new(Vec::new()),
        }
    }
}

impl Default for Broadcaster {
    fn default() -> Self {
        Self::new()
    }
}

impl Broadcaster {
    /// Subscribes to the event bus.
    /// Returns a receiver that will buffer up to 10,000 events.
    pub fn subscribe(&self) -> mpsc::Receiver<AppEvent> {
        let (tx, rx) = mpsc::sync_channel(10000);
        self.senders
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(tx);
        rx
    }
}

impl EventPublisher for Broadcaster {
    fn publish(&self, event: AppEvent) {
        let is_critical = event.is_critical();
        let mut pending_critical: Vec<mpsc::SyncSender<AppEvent>> = Vec::new();

        {
            let mut senders = self.senders.write().unwrap_or_else(|e| e.into_inner());

            senders.retain(|tx| match tx.try_send(event.clone()) {
                Ok(_) => true,
                Err(mpsc::TrySendError::Full(_)) => {
                    if is_critical {
                        pending_critical.push(tx.clone());
                    }
                    // Retain subscriber so the telemetry bus stays connected under backpressure.
                    true
                }
                Err(mpsc::TrySendError::Disconnected(_)) => false,
            });
        }

        // Deliver critical lifecycle/control events outside the RwLock with bounded
        // retry so an active consumer drains a slot without risking deadlock on an
        // abandoned subscriber.
        if !pending_critical.is_empty() {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut backoff_ms = 1u64;
            while !pending_critical.is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(backoff_ms));
                backoff_ms = (backoff_ms * 2).min(10);
                pending_critical.retain(|tx| match tx.try_send(event.clone()) {
                    Ok(_) | Err(mpsc::TrySendError::Disconnected(_)) => false,
                    Err(mpsc::TrySendError::Full(_)) => true,
                });
            }
        }
    }
}

pub struct Subscriber(mpsc::Receiver<AppEvent>);

impl Subscriber {
    pub fn new(rx: mpsc::Receiver<AppEvent>) -> Self {
        Self(rx)
    }
}

impl EventSubscriber for Subscriber {
    fn try_recv(&self) -> Result<AppEvent, mpsc::TryRecvError> {
        self.0.try_recv()
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<AppEvent, mpsc::RecvTimeoutError> {
        self.0.recv_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn test_multi_subscriber_delivery() {
        let bus = Broadcaster::new();
        let sub1 = bus.subscribe();
        let sub2 = bus.subscribe();

        bus.publish(AppEvent::RunCompleted {
            results: Vec::new(),
        });

        assert_eq!(
            sub1.try_recv().unwrap(),
            AppEvent::RunCompleted {
                results: Vec::new()
            }
        );
        assert_eq!(
            sub2.try_recv().unwrap(),
            AppEvent::RunCompleted {
                results: Vec::new()
            }
        );
    }

    #[test]
    fn test_subscriber_disconnect() {
        let bus = Broadcaster::new();
        let sub1 = bus.subscribe();

        {
            let _sub2 = bus.subscribe();
            assert_eq!(bus.senders.read().unwrap().len(), 2);
        } // sub2 dropped here

        // Publishing forces the bus to prune disconnected senders
        bus.publish(AppEvent::RunCompleted {
            results: Vec::new(),
        });

        assert_eq!(bus.senders.read().unwrap().len(), 1);
        assert_eq!(
            sub1.try_recv().unwrap(),
            AppEvent::RunCompleted {
                results: Vec::new()
            }
        );
    }

    #[test]
    fn test_event_ordering() {
        let bus = Broadcaster::new();
        let sub = bus.subscribe();

        bus.publish(AppEvent::ProcessingPhaseStarted {
            name: "A".to_string(),
            total_files: None,
        });
        bus.publish(AppEvent::RunCompleted {
            results: Vec::new(),
        });

        assert_eq!(
            sub.try_recv().unwrap(),
            AppEvent::ProcessingPhaseStarted {
                name: "A".to_string(),
                total_files: None
            }
        );
        assert_eq!(
            sub.try_recv().unwrap(),
            AppEvent::RunCompleted {
                results: Vec::new()
            }
        );
    }

    #[test]
    fn test_concurrent_publishing() {
        let bus = Arc::new(Broadcaster::new());
        let sub = bus.subscribe();

        let mut handles = vec![];
        for _ in 0..10 {
            let bus_clone = Arc::clone(&bus);
            handles.push(thread::spawn(move || {
                bus_clone.publish(AppEvent::RunCompleted {
                    results: Vec::new(),
                });
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        let mut count = 0;
        while sub.try_recv().is_ok() {
            count += 1;
        }
        assert_eq!(count, 10);
    }

    #[test]
    fn test_slow_subscriber_policy() {
        let bus = Broadcaster::new();

        let sub = bus.subscribe();

        for _ in 0..10000 {
            bus.publish(AppEvent::Warning {
                message: "test".to_string(),
            });
        }

        // The queue is now full. Next publish drops the transient event but retains the subscriber.
        bus.publish(AppEvent::Warning {
            message: "overflow".to_string(),
        });

        // Check that the bus retained the subscriber
        assert_eq!(bus.senders.read().unwrap().len(), 1);

        // `sub` should still have the original 10000 events
        let mut count = 0;
        while sub.try_recv().is_ok() {
            count += 1;
        }
        assert_eq!(count, 10000);
    }

    #[test]
    fn test_critical_event_delivered_even_when_queue_was_full() {
        let bus = Arc::new(Broadcaster::new());
        let sub = bus.subscribe();

        for _ in 0..10000 {
            bus.publish(AppEvent::Warning {
                message: "fill".to_string(),
            });
        }

        let bus_clone = Arc::clone(&bus);
        let pub_handle = thread::spawn(move || {
            bus_clone.publish(AppEvent::RunCompleted {
                results: Vec::new(),
            });
        });

        // Simulate a briefly lagging consumer that begins draining after 20ms
        thread::sleep(Duration::from_millis(20));
        let mut saw_completed = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match sub.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::RunCompleted { .. }) => {
                    saw_completed = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        pub_handle.join().unwrap();
        assert!(
            saw_completed,
            "Critical RunCompleted event must be delivered even after buffer saturation"
        );
    }
}
