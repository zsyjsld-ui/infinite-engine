use super::*;
use futures_util::future::BoxFuture;
use tokio::{
    io::AsyncWriteExt, net::{TcpListener, TcpStream},
    task::JoinSet, time::{sleep,timeout},
};

pub(super) type Planner = dyn Fn(Reader,Delivery) -> BoxFuture<'static,Result<Vec<Update>,Error>> + Send + Sync;
const DEADLINE: Duration = Duration::from_secs(5);

impl TransferStore {
    /// Start recovery and delivery immediately. The trusted receiver proposes
    /// local writes from the opaque body. It must have no external side effects:
    /// a timeout or a failed version check can require another proposal.
    pub fn serve<F,Fut>(&mut self, listener: TcpListener, propose: F) -> Result<(),Error>
    where
        F: Fn(Reader,Delivery) -> Fut + Send + Sync + 'static,
        Fut: Future<Output=Result<Vec<Update>,Error>> + Send + 'static,
    {
        if self.tasks.is_some() { return Err(Error::AlreadyRunning); }
        let mut tasks = JoinSet::new();
        let plan: Arc<Planner> = Arc::new(move |reader,request| Box::pin(propose(reader,request)));
        let client = self.client();
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = connections.join_next(), if !connections.is_empty() => {}
                    socket = listener.accept(), if connections.len() < 64 => {
                        let Ok((mut socket,_)) = socket else {
                            sleep(Duration::from_millis(100)).await;
                            continue;
                        };
                        let (db, plan) = (client.clone(), plan.clone());
                        connections.spawn(async move {
                            let _ = timeout(DEADLINE, async {
                                let frame = wire::Frame::read(&mut socket).await?;
                                let response = db.receive(frame,&*plan).await?;
                                socket.write_all(&response).await.map_err(|_| Error::Unavailable)
                            }).await;
                        });
                    }
                }
            }
        });
        for &id in self.client.links.keys() {
            let client = self.client();
            tasks.spawn(async move { client.deliver(id).await; });
        }
        self.tasks = Some(tasks);
        Ok(())
    }
}

impl TransferClient {
    pub(super) async fn receive(&self, frame: wire::Frame, plan: &Planner) -> Result<Vec<u8>,Error> {
        let ch = self.channel(frame.id())?;
        let (delivery,digest) = frame.delivery(self.local,&ch.link)?;
        let _guard = ch.receiving.lock().await;
        let sequence = delivery.operation.sequence;
        let stream = IN | ch.link.id;
        let result: Arc<[u8]> = [ch.link.remote.as_slice(),digest.as_slice()].concat().into();
        let last = self.db.last_receipt(stream).await?;
        if let Some(prior) = &last {
            if prior.operation.sequence == sequence {
                if prior.result != result { return Err(Error::InconsistentHistory); }
                // Reply from the original durable receipt, even when the
                // affected values have changed again in the meantime.
                return wire::reply(self.local,&ch.link,sequence,digest,prior.revision);
            }
        }
        if last.map_or(0,|r| r.operation.sequence) != sequence-1 { return Err(Error::Rejected); }
        let updates = match plan(self.reader(),delivery).await {
            Err(Error::Rejected) => return wire::reply(self.local,&ch.link,sequence,digest,0),
            other => other?,
        };
        check_updates(&updates)?;
        let tx = Transaction::new(Operation { stream,sequence },updates,result)?;
        let receipt = match self.db.commit(tx).await? {
            Confirmation::Committed { receipt, .. } | Confirmation::Replayed(receipt) => receipt,
        };
        wire::reply(self.local,&ch.link,sequence,digest,receipt.revision)
    }

    async fn attempt(&self, ch: &Channel) -> Result<bool,Error> {
        let state = self.snapshot(ch).await?;
        let Some(message) = state.pending else { return Ok(false) };
        let link = &ch.link;
        let remote = timeout(DEADLINE, async {
            let mut socket = TcpStream::connect(link.address).await.map_err(|_| Error::Unavailable)?;
            socket.write_all(&message.encode(link)?).await.map_err(|_| Error::Unavailable)?;
            message.verify(link,wire::Frame::read(&mut socket).await?)
        }).await.map_err(|_| Error::Timeout)??;

        // Only this link's single sender advances the acknowledgement
        // stream. No lock is held across the network round trip.
        let _guard = ch.sending.lock().await;
        let op = Operation { stream:ACK|link.id, sequence:message.sequence };
        let update = Update { key:RecordKey { table:PRIVATE, id:link.id },
            expected_revision:state.ack_revision, value:Some(remote.to_le_bytes().into()) };
        let mut result = link.remote.to_vec();
        result.extend(message.digest);
        result.extend(remote.to_le_bytes());
        self.db.commit(Transaction::new(op,vec![update],result.into())?).await?;
        Ok(true)
    }

    async fn deliver(&self, id: u64) {
        let ch = &self.links[&id];
        loop {
            match self.attempt(ch).await {
                Ok(sent) => {
                    if ch.failures.swap(0,Ordering::Relaxed) >= 3 {
                        eprintln!("跨服关键操作通道 {id} 已恢复");
                    }
                    if !sent { ch.wake.notified().await; }
                }
                Err(error) => {
                    let n = ch.failures.fetch_add(1,Ordering::Relaxed).saturating_add(1);
                    if n == 3 || (n > 3 && n.is_power_of_two()) {
                        eprintln!("跨服关键操作通道 {id} 未确认，已失败 {n} 次，将继续核对。{error:?}");
                    }
                    // Back off even if a client keeps retrying the same request.
                    let delay = (100u64 << (n-1).min(8)).min(15_000);
                    let spread = id.wrapping_mul(0x9e37_79b9_7f4a_7c15) % (delay/4);
                    sleep(Duration::from_millis(delay + spread)).await;
                }
            }
        }
    }
}
