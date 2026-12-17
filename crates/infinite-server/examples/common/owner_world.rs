use futures_util::{SinkExt, StreamExt};
use infinite_client::battle::BattleClient;
use infinite_core::{EntityId, CollisionMap, GridPosition};
use infinite_protocol::asset::MapAsset;
use infinite_runtime::BattleRuntime;
use infinite_server::{battle_application::{BattleApplication, OwnerProjection},quorum::world::{World,Admission}};
use std::{num::NonZeroU32,time::{Duration,Instant}};
use tokio::{net::TcpStream,time::sleep};
use tokio_tungstenite::{client_async,tungstenite::Message};

pub struct Sample;
impl BattleApplication for Sample {
    fn allow_early_attack_input(&self)->bool {true}
    fn can_spawn(&self,_:usize)->bool {true}
    fn born(&mut self,_:&[EntityId])->Result<(),String>{Ok(())}
    fn joined(&mut self,_:u64,_:EntityId)->Result<(),String>{Ok(())}
    fn observe(&mut self,_:&BattleRuntime)->Result<(),String>{Ok(())}
    fn projections(&self)->&[OwnerProjection]{&[]}
}

pub fn map() -> MapAsset {
    let n=|v|NonZeroU32::new(v).unwrap();
    MapAsset {map:CollisionMap::new(GridPosition::default(),n(16),n(16),n(256)).unwrap(),hash:[7;32]}
}

pub async fn player(world: World, account: u64) {
    let start=Instant::now();
    let ticket=loop {
        match world.grant(Admission { account, slot: 1+(account%2) as u16 }).await {
            Ok(grant)=>break grant,
            Err(infinite_server::quorum::Error::Reconnecting(r))=>
                sleep(Duration::from_millis(r.retry_ms+account*17)).await,
            Err(_)=>return,
        }
    };
    let addr=world.ws_endpoint().strip_prefix("ws://").unwrap().split('/').next().unwrap();
    let Ok(tcp)=TcpStream::connect(addr).await else {return};
    let Ok((mut ws,_))=client_async(world.ws_endpoint(),tcp).await else {return};
    if ws.send(Message::Binary(ticket.token_bytes.into())).await.is_err() {return}
    let mut client=BattleClient::new(map());
    while let Some(Ok(Message::Binary(frame)))=ws.next().await {
        let Ok((_,ack))=client.receive_coalesced(&frame,start.elapsed().as_micros() as u64) else {break};
        if let Some(ack)=ack {
            if ws.send(Message::Binary(ack.into())).await.is_err(){break}
        }
    }
}
