//! Connection-local terminal receipt replay, bounded independently of the
//! application lifetime ledger. Evicted requests cannot execute again.
use infinite_protocol::application::{AnyRequest, MAX_REPLY_WORDS, Reply, Request, STALE};
use std::collections::BTreeMap;

const CAPACITY: usize = 64;

#[derive(Debug)]
pub(crate) enum RequestError {
    Identity,
    Conflict,
    Application(String),
}

pub(crate) struct RequestWindow {
    epoch: u64,
    highest: u64,
    replies: BTreeMap<u64, (AnyRequest, Reply)>,
}

impl RequestWindow {
    pub(crate) fn new(epoch: u64) -> Self {
        Self {
            epoch,
            highest: 0,
            replies: BTreeMap::new(),
        }
    }

    pub(crate) fn execute(
        &mut self,
        request: impl Into<Request>,
        apply: impl FnOnce() -> Result<Reply, String>,
    ) -> Result<Reply, RequestError> {
        self.execute_any(AnyRequest::Fixed(request.into()), apply)
    }

    pub(crate) fn execute_any(
        &mut self,
        request: AnyRequest,
        apply: impl FnOnce() -> Result<Reply, String>,
    ) -> Result<Reply, RequestError> {
        let epoch = request.epoch();
        let sequence = request.sequence();
        if epoch != self.epoch || sequence == 0 {
            return Err(RequestError::Identity);
        }
        if let Some((old, reply)) = self.replies.get(&sequence) {
            if *old != request {
                return Err(RequestError::Conflict);
            }
            return Ok(reply.clone());
        }
        if sequence <= self.highest {
            return Ok(Reply::for_sequence(epoch, sequence, STALE, &[]).expect("validated identity"));
        }
        let reply = apply().map_err(RequestError::Application)?;
        if reply.epoch != epoch || reply.sequence != sequence || reply.words.len() > MAX_REPLY_WORDS {
            return Err(RequestError::Application("application reply invariant".into()));
        }
        if self.replies.len() == CAPACITY {
            self.replies.pop_first();
        }
        self.highest = sequence;
        self.replies.insert(sequence, (request, reply.clone()));
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinite_protocol::application::{Command, PayloadRequest};

    fn c(sequence: u64) -> Command {
        Command {
            epoch: 7,
            sequence,
            kind: 1,
            argument: 23,
        }
    }

    #[test]
    fn success_and_refusal_are_terminal_and_conflicts_cannot_reexecute() {
        let mut w = RequestWindow::new(7);
        for status in [0, 3] {
            let command = c(status as u64 + 1);
            let reply = w
                .execute(command, || Ok(Reply::new(command, status, &[8]).unwrap()))
                .unwrap();
            assert_eq!(
                w.execute(command, || panic!("duplicate execution")).unwrap(),
                reply
            );
            assert!(w.execute(Command { argument: 24, ..command }, || panic!()).is_err());
        }
        assert!(w.execute(Command { epoch: 8, ..c(99) }, || panic!()).is_err());

        // Variable NA01 (kind = 3) requests share the same monotonic replay/conflict window:
        let var_req = AnyRequest::Variable(PayloadRequest {
            epoch: 7,
            sequence: 10,
            kind: 205,
            flags: 1,
            target: None,
            payload: vec![1, 2, 3],
        });
        let v_reply = w
            .execute_any(var_req.clone(), || Ok(Reply::for_sequence(7, 10, 0, &[99]).unwrap()))
            .unwrap();
        assert_eq!(w.execute_any(var_req, || panic!("duplicate var")).unwrap(), v_reply);
    }

    #[test]
    fn eviction_does_not_turn_old_request_into_a_new_payment() {
        let mut w = RequestWindow::new(7);
        for seq in 1..=100 {
            let command = c(seq);
            w.execute(command, || Ok(Reply::new(command, 0, &[]).unwrap()))
                .unwrap();
        }
        assert_eq!(w.replies.len(), 64);
        assert_eq!(
            w.execute(c(1), || panic!("evicted request reexecuted"))
                .unwrap()
                .status,
            STALE
        );
        assert_eq!(w.execute(c(100), || panic!()).unwrap().status, 0);
    }

    #[test]
    fn adapter_failure_does_not_cache_a_fabricated_receipt() {
        let mut w = RequestWindow::new(7);
        assert!(w.execute(c(1), || Err("fatal adapter invariant".into())).is_err());
        assert_eq!(w.highest, 0);
        assert!(w.replies.is_empty());
    }
}
