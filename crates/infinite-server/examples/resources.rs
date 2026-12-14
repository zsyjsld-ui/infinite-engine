//! Public read-only asset origin. Terminate HTTPS in a proxy on this host.
//! cargo run -p infinite-server --example resources -- PUBLIC_DIR [Mbps] [port]
use infinite_server::resources::ResourceServer;
use std::{io, net::SocketAddr, time::Duration};

fn usage() -> io::Error {
    io::Error::other("usage: resources PUBLIC_DIR [nominal_mbps] [loopback_port]")
}

#[tokio::main(flavor="current_thread")]
async fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().ok_or_else(usage)?;
    let mbps = args.next().unwrap_or_else(|| "200".into()).parse().map_err(|_|usage())?;
    let port = args.next().unwrap_or_else(|| "8920".into()).parse().map_err(|_|usage())?;
    if args.next().is_some() { return Err(usage()); }
    let bind = SocketAddr::from(([127,0,0,1],port));
    let service = ResourceServer::start(bind,dir,mbps).await?;
    println!("http://{}/assets/",service.local_addr());
    eprintln!("资源服标称 {mbps} Mbps，初始发送上限 {} kbps。仅提供公开目录的文件。", service.stats().target_kbps);
    let mut last = service.stats();
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let now = service.stats();
        if now.reductions != last.reductions {
            eprintln!("资源出口写入受阻，已调低发送预算。当前上限 {} kbps。",now.target_kbps);
        } else if now.target_kbps != last.target_kbps {
            eprintln!("资源出口恢复，当前上限 {} kbps。",now.target_kbps);
        }
        last = now;
    }
}
