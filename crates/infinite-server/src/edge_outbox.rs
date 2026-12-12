//! Bounded FIFO batches shared by the WS and WT edge writers.
use infinite_protocol::bundle::{
    BundleError, MAX_BUNDLE_SUBFRAMES, MAX_BUNDLE_TOTAL_BYTES, encode_coalesced_or_single,
    has_compressible_stream_header, is_coalesced_bundle,
};
use tokio::sync::mpsc;

const SAFE_EDGE_BUNDLE_BYTES: usize = MAX_BUNDLE_TOTAL_BYTES - 1024;

#[derive(Default)]
pub(crate) struct EdgeOutbox {
    frames: Vec<Vec<u8>>,
    deferred: Option<Vec<u8>>,
}

fn standalone(frame: &[u8]) -> bool {
    frame.starts_with(b"NC01") || is_coalesced_bundle(frame)
}

impl EdgeOutbox {
    // Safe in select!: no suspension after taking the first available packet.
    // Always return to the select loop between batches so inbound ACKs get a turn.
    pub async fn recv(
        &mut self,
        rx: &mut mpsc::Receiver<Vec<u8>>,
    ) -> Option<Result<Vec<u8>, BundleError>> {
        let first = match self.deferred.take() {
            Some(frame) => frame,
            None => rx.recv().await?,
        };
        if standalone(&first) {
            return Some(Ok(first));
        }
        self.frames.clear();
        let mut bytes = 16 + first.len() + 5;
        self.frames.push(first);
        while self.frames.len() < MAX_BUNDLE_SUBFRAMES {
            let Ok(next) = rx.try_recv() else { break };
            bytes += next.len() + 5;
            if standalone(&next) || bytes > SAFE_EDGE_BUNDLE_BYTES {
                self.deferred = Some(next);
                break;
            }
            self.frames.push(next);
        }
        if self.frames.len() == 1 && !has_compressible_stream_header(&self.frames[0]) {
            return self.frames.pop().map(Ok);
        }
        let wire = encode_coalesced_or_single(&self.frames);
        self.frames.clear();
        Some(wire)
    }

    pub fn drain_one(&mut self, rx: &mut mpsc::Receiver<Vec<u8>>) -> Option<Vec<u8>> {
        self.deferred.take().or_else(|| rx.try_recv().ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_protocol::bundle::visit_coalesced_subframes;

    #[tokio::test]
    async fn burst_is_split_by_bytes_count_worker_boundary_and_cutover() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut outbox = EdgeOutbox::default();
        let large = vec![1u8; 150 * 1024];
        let worker = encode_coalesced_or_single(&[b"worker-a", b"worker-b"]).unwrap();
        tx.try_send(large.clone()).unwrap();
        tx.try_send(large.clone()).unwrap();
        tx.try_send(worker.clone()).unwrap();
        for i in 0..17u8 {
            tx.try_send(vec![i]).unwrap();
        }
        tx.try_send(b"NC01cutover".to_vec()).unwrap();
        tx.try_send(b"after".to_vec()).unwrap();
        drop(tx);

        for expected in [large.clone(), large, worker] {
            assert_eq!(outbox.recv(&mut rx).await.unwrap().unwrap(), expected);
        }
        let wire = outbox.recv(&mut rx).await.unwrap().unwrap();
        let mut ids = Vec::new();
        visit_coalesced_subframes::<BundleError, _>(&wire, |s| {
            ids.push(s[0]);
            Ok(())
        }).unwrap();
        assert_eq!(ids, (0..16).collect::<Vec<u8>>());
        assert_eq!(outbox.recv(&mut rx).await.unwrap().unwrap(), [16]);
        // A concurrent route shutdown must drain the deferred redirect first.
        assert_eq!(outbox.drain_one(&mut rx).unwrap(), b"NC01cutover");
        assert_eq!(outbox.drain_one(&mut rx).unwrap(), b"after");
        assert!(outbox.recv(&mut rx).await.is_none());
    }
}
