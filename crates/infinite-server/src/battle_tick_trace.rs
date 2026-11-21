//! Optional bounded measurements; never stores identities, packets or secrets.
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const CAPACITY: usize = 32_000;
pub(super) struct TickTrace {
    start_unix_us: u128,
    rows: Vec<[u64; 10]>,
    overflow: u64,
}
impl TickTrace {
    pub(super) fn from_env(start: Instant) -> Option<Self> {
        (std::env::var("INFINITE_MEASURE_TICKS").as_deref() == Ok("1")).then(|| Self {
            start_unix_us: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
                .as_micros().saturating_sub(start.elapsed().as_micros()),
            rows: Vec::with_capacity(CAPACITY), overflow: 0,
        })
    }
    pub(super) fn push(&mut self, row: [u64; 10]) {
        if self.rows.len() < CAPACITY { self.rows.push(row); } else { self.overflow += 1; }
    }
    pub(super) fn json_fields(&self) -> String {
        format!(",\"tick_trace\":{{\"start_unix_us\":{},\"columns\":[\"begin_elapsed_us\",\"logical_tick\",\"idle\",\"total_ns\",\"simulate_ns\",\"application_ns\",\"owner_ns\",\"capture_ns\",\"poll_ns\",\"wake_late_us\"],\"capacity_bytes\":{},\"overflow\":{},\"rows\":{:?}}}",
            self.start_unix_us, self.rows.capacity()*std::mem::size_of::<[u64;10]>(), self.overflow, self.rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_tick_trace_preserves_first_rows_and_reports_overflow() {
        let mut trace=TickTrace { start_unix_us: 0, rows: Vec::with_capacity(CAPACITY), overflow:0 };
        for i in 0..CAPACITY+3 { trace.push([i as u64;10]); }
        assert_eq!(trace.rows.len(),CAPACITY); assert_eq!(trace.rows[CAPACITY-1][0],(CAPACITY-1)as u64);
        assert_eq!(trace.overflow,3); assert_eq!(trace.rows.capacity(),CAPACITY);
        assert!(trace.json_fields().contains("\"overflow\":3"));
    }
}
