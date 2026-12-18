//! Small independent incident windows. Keep only known counters, including
//! when restoring from an untrusted or partially written diagnostics file.
use super::*;
mod storage;
#[cfg(test)]
mod tests;
pub(super) use storage::{restore, save};

const BEFORE: u64 = 30_000;
const AFTER: u64 = 15_000;
const COOLDOWN: u64 = 60_000;
const KEEP: usize = 3;
// Three episodes plus envelope must fit the existing 32 KiB management tunnel.
const PRE_BYTES: usize = 6400;
const POST_BYTES: usize = 4200;
const CASE_BYTES: usize = 10_000;

// Append-only v1 on-disk dictionary. Only indices and integers are persisted.
const EVENTS: &[&str] = &[
    "start",
    "machine",
    "transport",
    "lane",
    "drain_begin",
    "drain_retry",
    "drain_ok",
    "traffic",
    "stop",
    "open",
    "open_failed",
    "scene",
    "asset_failed",
    "window",
    "close",
    "disconnect",
];
const KEYS: &[&str] = &[
    "lanes",
    "cpuPressure",
    "memoryPressure",
    "diskPressure",
    "congested",
    "foregroundKbps",
    "bulkKbps",
    "ceilingKbps",
    "steal",
    "burst",
    "retransmit",
    "recovering",
    "tcpKnown",
    "tcpOut",
    "tcpRetries",
    "lane",
    "epoch",
    "players",
    "workUs",
    "missed",
    "lateMs",
    "busy",
    "outKbps",
    "targetKbps",
    "saturated",
    "queueSamples",
    "queueAgeMs",
    "queueP95Us",
    "queueMaxUs",
    "pending",
    "oldestMs",
    "writeMs",
    "readMs",
    "diskQueueMs",
    "failedArchives",
    "checkpointFailures",
    "overdue",
    "blocked",
    "unsafeMaps",
    "rejected",
    "bans",
    "elapsedMs",
    "accepted",
    "closed",
    "receivedBytes",
    "sentBytes",
    "failed",
    "samples",
    "readFailures",
    "foreground",
    "connected",
    "combat",
    "stalled",
    "worstGapMs",
    "rttMs",
    "jitterMs",
    "bufferedBytes",
    "uploadBytes",
    "peerBytes",
    "originBytes",
    "localBytes",
    "earlyExits",
];
const SIGNALS: &[(&str, &str, u64)] = &[
    ("save_wait", "oldestMs", 3000),
    ("save_failed", "failedArchives", 1),
    ("drain_retry", "drain_retry", 1),
    ("slow_drain", "elapsedMs", 3000),
    ("combat_queue", "queueP95Us", 100_000),
    ("tick_delay", "lateMs", 250),
    ("frame_stall", "worstGapMs", 250),
    ("link_delay", "rttMs", 300),
    ("input_stall", "stalled", 1),
    ("disconnect", "disconnect", 1),
    ("open_failed", "open_failed", 1),
    ("asset_failure", "readFailures", 3),
    ("checkpoint_failure", "checkpointFailures", 1),
    ("service_error", "failed", 1),
    ("slow_write", "writeMs", 1000),
    ("scene_wait", "elapsedMs", 8000),
];

struct Sample {
    seq: u64,
    utc: u64,
    up: u64,
    kind: usize,
    values: Vec<(usize, u64)>,
}
impl Sample {
    fn value(&self, key: &str) -> u64 {
        self.values
            .iter()
            .find(|(i, _)| KEYS[*i] == key)
            .map_or(0, |(_, v)| *v)
    }
    fn signals(&self) -> u64 {
        let v = |k| self.value(k);
        let one = |i: usize| u64::from(v(SIGNALS[i].1) >= SIGNALS[i].2) << i;
        match EVENTS[self.kind] {
            "lane" => {
                let fresh = v("queueSamples") > 0
                    && self
                        .values
                        .iter()
                        .any(|(i, age)| KEYS[*i] == "queueAgeMs" && *age <= 5000);
                one(0) | one(1) | if fresh { one(4) } else { 0 } | one(5) | one(12) | one(14)
            }
            "drain_retry" => 1 << 2,
            "drain_ok" => one(3),
            "disconnect" => 1 << 9,
            "open_failed" => 1 << 10,
            "stop" => one(13),
            "scene" => one(15),
            "window" => {
                one(11)
                    | if v("foreground") == 1 {
                        one(6) | one(8) | if v("connected") == 1 { one(7) } else { 0 }
                    } else {
                        0
                    }
            }
            _ => 0,
        }
    }
    fn json(&self) -> String {
        let mut text = format!(
            r#"{{"seq":{},"utcMs":{},"upMs":{},"event":"{}","data":{{"#,
            self.seq, self.utc, self.up, EVENTS[self.kind]
        );
        for (n, (id, v)) in self.values.iter().enumerate() {
            if n > 0 {
                text.push(',')
            }
            let _ = write!(text, r#""{}":{}"#, KEYS[*id], v);
        }
        text.push_str("}}");
        text
    }
    // Measure this schema without formatting or allocating on the sampler.
    fn bytes(&self) -> usize {
        let digits = |v: u64| v.checked_ilog10().unwrap_or(0) as usize + 1;
        r#"{"seq":,"utcMs":,"upMs":,"event":"","data":{}},"#.len()
            + digits(self.seq)
            + digits(self.utc)
            + digits(self.up)
            + EVENTS[self.kind].len()
            + self.values.len().saturating_sub(1)
            + self
                .values
                .iter()
                .map(|(i, v)| KEYS[*i].len() + 3 + digits(*v))
                .sum::<usize>()
    }
}

#[derive(Clone)]
struct Case {
    run: u64,
    trigger: Arc<Sample>,
    signals: u64,
    repeats: u64,
    restored: bool,
    complete: bool,
    before_cut: bool,
    after_cut: bool,
    rows: Vec<Arc<Sample>>,
    post_bytes: usize,
}
impl Case {
    fn json(&self) -> String {
        let text = self.render();
        if text.len() <= CASE_BYTES {
            return text;
        }
        // Preserve the trigger and follow-up even for very wide rows.
        let mut clipped = self.clone();
        let mut excess = text.len() - CASE_BYTES;
        clipped.rows.retain(|row| {
            if excess == 0 || row.seq >= self.trigger.seq {
                return true;
            }
            excess = excess.saturating_sub(row.bytes());
            false
        });
        clipped.before_cut = true;
        clipped.render()
    }
    fn render(&self) -> String {
        let mut text = format!(
            r#"{{"run":{},"triggerSeq":{},"triggerUtcMs":{},"complete":{},"restored":{},"beforeTruncated":{},"afterTruncated":{},"repeats":{},"signals":["#,
            self.run,
            self.trigger.seq,
            self.trigger.utc,
            self.complete && !self.after_cut,
            self.restored,
            self.before_cut,
            self.after_cut,
            self.repeats
        );
        let mut first = true;
        for (i, (code, key, threshold)) in SIGNALS.iter().enumerate() {
            if self.signals & (1 << i) == 0 {
                continue;
            }
            if !first {
                text.push(',')
            }
            first = false;
            let _ = write!(
                text,
                r#"{{"code":"{code}","metric":"{key}","threshold":{threshold}}}"#
            );
        }
        text.push_str("],\"events\":[");
        for (i, row) in self.rows.iter().enumerate() {
            if i > 0 {
                text.push(',')
            }
            text.push_str(&row.json());
        }
        text.push_str("]}");
        text
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    recent: VecDeque<Arc<Sample>>,
    cases: VecDeque<Case>,
    last_hit: u64,
    last_save: u64,
    pub(super) dirty: bool,
    suppressed: u64,
    retry: Option<Instant>,
}

impl Recorder {
    pub(super) fn record(
        &mut self,
        run: u64,
        seq: u64,
        utc: u64,
        up: u64,
        event: &str,
        fields: &[(&str, u64)],
    ) {
        let Some(kind) = EVENTS.iter().position(|k| *k == event) else {
            return;
        };
        let values = fields
            .iter()
            .filter_map(|(k, v)| KEYS.iter().position(|n| n == k).map(|i| (i, *v)))
            .collect();
        let row = Arc::new(Sample {
            seq,
            utc,
            up,
            kind,
            values,
        });
        let signals = row.signals();
        while self
            .recent
            .front()
            .is_some_and(|r| up.saturating_sub(r.up) > BEFORE)
            || self.recent.len() >= 128
        {
            self.recent.pop_front();
        }
        let mut open = signals != 0;
        if let Some(case) = self
            .cases
            .front_mut()
            .filter(|c| !c.restored && c.run == run)
        {
            let age = up.saturating_sub(case.trigger.up);
            if !case.complete {
                // A long pause cannot be silently presented as a complete post-window.
                if age <= AFTER + 5000 {
                    if case.trigger.value("lane") != 0
                        && row.value("lane") != 0
                        && row.value("lane") != case.trigger.value("lane")
                        && signals == 0
                    {
                        // Keep space for the affected lane and machine pressure.
                    } else if case.post_bytes + row.bytes() <= POST_BYTES {
                        case.post_bytes += row.bytes();
                        case.rows.push(row.clone());
                    } else {
                        case.after_cut = true
                    }
                    if signals != 0 {
                        case.repeats += 1;
                        case.signals |= signals;
                        open = false;
                    }
                } else {
                    case.after_cut = true
                }
                case.complete = age >= AFTER;
                if case.complete
                    || up.saturating_sub(self.last_save) >= 5000
                    || matches!(event, "drain_ok" | "drain_retry" | "stop" | "close")
                {
                    self.dirty = true;
                }
            }
            if open && up.saturating_sub(self.last_hit) < COOLDOWN && signals & !case.signals == 0 {
                self.suppressed += 1;
                open = false;
            }
        }
        if signals != 0 {
            self.last_hit = up;
        }
        if open {
            let mut bytes = 0;
            let mut before_cut = up < BEFORE
                || self
                    .recent
                    .front()
                    .is_none_or(|r| up - r.up + 5000 < BEFORE);
            let mut rows = Vec::new();
            for old in self.recent.iter().rev() {
                if row.value("lane") != 0
                    && old.value("lane") != 0
                    && row.value("lane") != old.value("lane")
                {
                    continue;
                }
                if bytes + old.bytes() > PRE_BYTES {
                    before_cut = true;
                    break;
                }
                bytes += old.bytes();
                rows.push(old.clone());
            }
            rows.reverse();
            rows.push(row.clone());
            self.cases.push_front(Case {
                run,
                trigger: row.clone(),
                signals,
                repeats: 0,
                restored: false,
                complete: false,
                before_cut,
                after_cut: false,
                rows,
                post_bytes: 0,
            });
            self.cases.truncate(KEEP);
            self.dirty = true;
        }
        if self.dirty {
            self.last_save = up
        }
        self.recent.push_back(row);
    }
}

impl RunLog {
    /// Copy only the bounded typed windows. No file access on the caller.
    pub fn incident_bundle(&self) -> String {
        let i = &self.0;
        let (cases, suppressed, evicted, seq, recent) = {
            let h = i.history.lock().unwrap_or_else(|e| e.into_inner());
            (
                h.incident.cases.clone(),
                h.incident.suppressed,
                h.removed,
                h.seq,
                if h.incident.cases.is_empty() {
                    h.incident.recent.clone()
                } else {
                    VecDeque::new()
                },
            )
        };
        let mut result = format!(
            concat!(
                r#"{{"schema":1,"type":"infinite-incident","engine":"{}","side":"{}","exportUtcMs":{},"#,
                r#""beforeMs":{},"afterMs":{},"diskEnabled":{},"diskDropped":{},"incidentErrors":{},"#,
                r#""loading":{},"skipped":{},"evicted":{},"suppressed":{},"lastSeq":{},"incidents":["#
            ),
            env!("CARGO_PKG_VERSION"),
            i.role,
            utc(),
            BEFORE,
            AFTER,
            i.enabled,
            i.loss.disk.load(Relaxed),
            i.loss.incidents.load(Relaxed),
            i.sender.is_some() && !i.loss.restored.load(std::sync::atomic::Ordering::Acquire),
            i.loss.skipped.load(Relaxed),
            evicted,
            suppressed,
            seq
        );
        for (index, case) in cases.iter().enumerate() {
            if index != 0 {
                result.push(',')
            }
            result.push_str(&case.json());
        }
        if cases.is_empty() {
            result.push_str("],\"recent\":[");
            let mut bytes = 0;
            let mut items = vec![];
            for row in recent.iter().rev() {
                bytes += row.bytes();
                if bytes > HISTORY {
                    break;
                }
                items.push(row.json());
            }
            items.reverse();
            result.push_str(&items.join(","));
        }
        result.push_str("]}");
        result
    }
}
