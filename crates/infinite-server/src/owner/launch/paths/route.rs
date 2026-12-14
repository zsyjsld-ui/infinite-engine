//! Optional read-only local overlay metadata. No command comes from a
//! remote machine. Only the transport class leaves the helper process.
use super::*;

pub(super) fn refresh(site:&Arc<Station>,target:&Target) {
    #[cfg(target_os="linux")]
    {
        if !matches!(target.local.ip(),std::net::IpAddr::V6(ip) if ip.segments()[..3]==[0xfd7a,0x115c,0xa1e0]) {return}
        let label=target.label.clone();
        let peers=target.peers.clone();
        let weak=Arc::downgrade(site);
        tokio::task::spawn_blocking(move ||{
            use std::process::{Command,Stdio};
            if !std::path::Path::new("/usr/bin/tailscale").is_file() {return}
            let Ok(output)=Command::new("/usr/bin/python3").args(["-I","-S","-c",include_str!("route.py")])
                .args(peers.iter().map(|p|p.2.ip().to_string()))
                .stdin(Stdio::null()).stderr(Stdio::null()).output() else {return};
            if !output.status.success() {return}
            let Some(site)=weak.upgrade() else {return};
            let mut history=site.paths.lock().unwrap();
            if history.group!=label {return}
            for ((_,id,_),code) in peers.iter().zip(output.stdout) {
                if let Some(hop)=history.hops.iter_mut().find(|h|h.id==*id) {
                    hop.route=Some((Instant::now(),match code {b'D'=>"direct",b'P'=>"peer",b'R'=>"derp",_=>"unknown"}));
                }
            }
        });
    }
    #[cfg(not(target_os="linux"))]
    let _=(site,target);
}
