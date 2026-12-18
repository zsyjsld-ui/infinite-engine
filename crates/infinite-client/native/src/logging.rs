use super::*;
use infinite_client::diagnostics::{Component, RunLog};

#[derive(Clone)]
pub(super) struct Telemetry {
    pub events: RunLog,
    window: Arc<Mutex<Window>>,
}

#[derive(Default)]
struct Window {
    last: Option<Instant>,
    failures: u64,
    samples: u64,
    max: Sample,
}

impl Telemetry {
    pub fn new(directory: Option<std::path::PathBuf>) -> Self {
        Self {
            events: RunLog::new(
                Component::Native,
                directory.map(|p| p.join("infinite-runtime")),
            ),
            window: Default::default(),
        }
    }

    pub fn sample(&self, s: Sample, state: &State, now: Instant) {
        let Ok(mut guard) = self.window.try_lock() else {
            return;
        };
        let w = &mut *guard;
        if w.max.connected && w.max.foreground && s.foreground && !s.connected {
            self.events.record("disconnect", &[]);
        }
        w.samples += 1;
        w.max.foreground = s.foreground;
        w.max.connected = s.connected;
        w.max.combat |= s.combat;
        w.max.stalled |= s.foreground && s.stalled;
        if s.foreground {
            w.max.frame_ms = w.max.frame_ms.max(s.frame_ms);
        }
        if s.foreground && s.connected {
            w.max.rtt_ms = w.max.rtt_ms.max(s.rtt_ms);
        }
        w.max.jitter_ms = w.max.jitter_ms.max(s.jitter_ms);
        w.max.queued_bytes = w.max.queued_bytes.max(s.queued_bytes);
        if now.saturating_duration_since(*w.last.get_or_insert(now)) >= Duration::from_secs(5) {
            let done = std::mem::replace(
                w,
                Window {
                    last: Some(now),
                    max: Sample {
                        foreground: s.foreground,
                        connected: s.connected,
                        ..Sample::default()
                    },
                    ..Default::default()
                },
            );
            drop(guard);
            self.report(done, state);
        }
    }

    pub fn failure(&self) {
        if let Ok(mut w) = self.window.lock() {
            w.failures += 1;
            if w.failures == 1 {
                self.events.record("asset_failed", &[])
            }
        }
    }

    fn report(&self, w: Window, state: &State) {
        let s = w.max;
        self.events.record(
            "window",
            &[
                ("samples", w.samples),
                ("readFailures", w.failures),
                ("foreground", s.foreground as u64),
                ("connected", s.connected as u64),
                ("combat", s.combat as u64),
                ("stalled", s.stalled as u64),
                ("worstGapMs", s.frame_ms as u64),
                ("rttMs", s.rtt_ms as u64),
                ("jitterMs", s.jitter_ms as u64),
                ("bufferedBytes", s.queued_bytes as u64),
                ("uploadBytes", state.stats.sent.get()),
                ("peerBytes", state.stats.peer.get()),
                ("originBytes", state.stats.origin.get()),
                ("localBytes", state.stats.local.get()),
                ("earlyExits", state.stats.early_exits.get()),
            ],
        );
    }

    pub fn finish(&self) {
        self.events.wait_for_writer(Duration::from_millis(100));
    }

    pub fn close(&self, state: &State) {
        if let Ok(mut w) = self.window.lock() {
            self.report(std::mem::take(&mut *w), state);
        }
        self.events.record("close", &[]);
        self.finish();
    }
}
