//! A bounded, one-session TCP/UDP comparison between cooperating hosts.
use super::percentile;
use std::{io, net::{IpAddr, SocketAddr}, time::{Duration, Instant}};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    time::{sleep_until, timeout},
};

pub const COUNT: usize = 40;
const SIZE: usize = 768;
const HELLO: &[u8; 8] = b"IEDCHK01";
const END: u8 = 255;
const UPLOAD: usize = 128 * 1024;

pub struct Pair {
    tcp: TcpListener,
    udp: UdpSocket,
}

impl Pair {
    pub async fn bind(addr: SocketAddr) -> io::Result<Self> {
        let tcp = TcpListener::bind(addr).await?;
        let udp = UdpSocket::bind(tcp.local_addr()?).await?;
        Ok(Self { tcp, udp })
    }

    pub fn address(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }

    pub async fn serve(self, allow: IpAddr) -> io::Result<()> {
        let (mut stream, source) = timeout(Duration::from_secs(90), async {
            loop {
                let (socket, from) = self.tcp.accept().await?;
                if from.ip() == allow {
                    return Ok::<_, io::Error>((socket, from));
                }
            }
        }).await??;
        timeout(Duration::from_secs(14), async {
            stream.set_nodelay(true)?;
            let mut header = [0; HELLO.len()];
            stream.read_exact(&mut header).await?;
            if &header != HELLO {
                return Err(io::Error::other("不兼容的体检端"));
            }
            let mut cookie = [0u8; 16];
            getrandom::fill(&mut cookie).map_err(|_| io::Error::other("无法生成会话标记"))?;
            stream.write_all(HELLO).await?;
            stream.write_all(&cookie).await?;
            let mut packet = [0u8; SIZE + 1];
            let mut echoed = [false; COUNT];
            let mut next = 0;
            loop {
                tokio::select! {
                    b = stream.read_u8() => {
                        let b = b?;
                        if b == END && next == COUNT { break; }
                        if next >= COUNT || b as usize != next {
                            return Err(io::Error::other("体检序号不匹配"));
                        }
                        stream.write_u8(b).await?;
                        next += 1;
                    }
                    got = self.udp.recv_from(&mut packet) => {
                        let (size, from) = got?;
                        let i = packet[16] as usize;
                        if from.ip() == source.ip() && size == SIZE && packet[..16] == cookie
                            && i < COUNT && !echoed[i]
                        {
                            echoed[i] = true;
                            // An unreachable UDP path must not abort the TCP comparison.
                            let _ = self.udp.send_to(&packet[..SIZE], from).await;
                        }
                    }
                }
            }
            // A fixed small upload, acknowledged only after the entire block.
            let mut buf = [0u8; 8192];
            for _ in 0..UPLOAD / buf.len() {
                stream.read_exact(&mut buf).await?;
            }
            stream.write_u8(END).await
        }).await?
    }
}

#[derive(Clone, Default)]
pub struct Samples {
    pub received: usize,
    pub median_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub jitter_us: Option<u64>,
}

impl Samples {
    fn summarize(times: [Option<u64>; COUNT]) -> Self {
        let mut delays: Vec<_> = times.iter().copied().flatten().collect();
        let mut jitter: Vec<_> = times.windows(2).filter_map(|pair| {
            Some(pair[0]?.abs_diff(pair[1]?))
        }).collect();
        Self {
            received: delays.len(),
            median_us: percentile(&mut delays, 50),
            p95_us: percentile(&mut delays, 95),
            jitter_us: percentile(&mut jitter, 95),
        }
    }
}

pub struct Link {
    pub tcp: Samples,
    pub udp: Samples,
    pub udp_sent: usize,
    pub udp_error: bool,
    pub upload_kbps: Option<u64>,
    pub loopback: bool,
}

impl Link {
    pub fn prefer_tcp(&self) -> bool {
        self.tcp.received == COUNT && (self.udp_error || self.udp.received < COUNT - 1
            || self.udp.p95_us.unwrap_or(u64::MAX) > self.tcp.p95_us.unwrap_or(0).saturating_add(80_000))
    }
}

fn record(
    times: &mut [Option<u64>; COUNT],
    sent: &[Instant],
    i: usize,
    now: Instant,
) {
    if let Some(start) = sent.get(i) {
        let elapsed = now.saturating_duration_since(*start);
        if elapsed <= Duration::from_secs(1) {
            times[i].get_or_insert(elapsed.as_micros() as u64);
        }
    }
}

pub async fn check(peer: Option<SocketAddr>) -> io::Result<Link> {
    if let Some(addr) = peer {
        return probe(addr).await;
    }
    let pair = Pair::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let addr = pair.address()?;
    let (link, ()) = tokio::try_join!(probe(addr), pair.serve(addr.ip()))?;
    Ok(link)
}

async fn probe(addr: SocketAddr) -> io::Result<Link> {
    timeout(Duration::from_secs(14), async {
        let mut stream = timeout(Duration::from_secs(3), TcpStream::connect(addr)).await??;
        stream.set_nodelay(true)?;
        let udp = UdpSocket::bind(SocketAddr::new(stream.local_addr()?.ip(), 0)).await.ok();
        let mut packet = [0u8; SIZE];
        stream.write_all(HELLO).await?;
        let mut ready = [0u8; 24];
        timeout(Duration::from_secs(2), stream.read_exact(&mut ready)).await??;
        if &ready[..8] != HELLO {
            return Err(io::Error::other("对端没有运行配套的体检工具"));
        }
        packet[..16].copy_from_slice(&ready[8..]);
        let mut sent = Vec::with_capacity(COUNT);
        let mut tcp_rtt = [None; COUNT];
        let mut udp_rtt = [None; COUNT];
        let mut response = [0u8; SIZE + 1];
        let mut next = tokio::time::Instant::now();
        let mut udp_ok = udp.is_some();
        let mut udp_sent = 0;
        loop {
            tokio::select! {
                _ = sleep_until(next) => {
                    if sent.len() == COUNT { break; }
                    let seq = sent.len() as u8;
                    sent.push(Instant::now());
                    stream.write_u8(seq).await?;
                    packet[16] = seq;
                    if udp_ok {
                        udp_ok = udp.as_ref().unwrap().send_to(&packet, addr).await.is_ok();
                        udp_sent += usize::from(udp_ok);
                    }
                    next = tokio::time::Instant::now() + if sent.len() < COUNT {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_secs(1)
                    };
                }
                b = stream.read_u8() => {
                    record(&mut tcp_rtt, &sent, b? as usize, Instant::now());
                }
                got = async { udp.as_ref().unwrap().recv_from(&mut response).await }, if udp_ok => {
                    if let Ok((size, from)) = got {
                        if size == SIZE && from == addr && response[..16] == packet[..16] {
                            record(&mut udp_rtt, &sent, response[16] as usize, Instant::now());
                        }
                    } else {
                        udp_ok = false;
                    }
                }
            }
            if udp_rtt.iter().all(Option::is_some) && tcp_rtt.iter().all(Option::is_some) {
                break;
            }
        }
        let mut payload = vec![0u8; UPLOAD];
        getrandom::fill(&mut payload).map_err(|_| io::Error::other("无法生成合成数据"))?;
        let start = Instant::now();
        let upload_kbps = timeout(Duration::from_secs(5), async {
            stream.write_u8(END).await?;
            stream.write_all(&payload).await?;
            // Allow for late echoes that missed the RTT deadline.
            for _ in 0..=COUNT {
                if stream.read_u8().await? == END {
                    return Ok::<_, io::Error>((UPLOAD as u64 * 8000) / (start.elapsed().as_micros() as u64).max(1));
                }
            }
            Err(io::Error::other("未收到传输确认"))
        }).await.ok().and_then(Result::ok);
        Ok(Link {
            tcp: Samples::summarize(tcp_rtt),
            udp: Samples::summarize(udp_rtt),
            udp_sent,
            udp_error: !udp_ok,
            upload_kbps,
            loopback: addr.ip().is_loopback(),
        })
    }).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_reordered_and_duplicate_samples_do_not_improve_delivery() {
        let start = Instant::now();
        let sent = [start; 4];
        let mut data = [None; COUNT];
        for (index, ms) in [(1, 39), (0, 50), (1, 2), (2, 1001), (3, 40), (4, 6)] {
            record(&mut data, &sent, index, start + Duration::from_millis(ms));
        }
        let samples = Samples::summarize(data);
        assert_eq!(samples.received, 3);
        assert_eq!(samples.median_us, Some(40_000));
        assert_eq!(samples.p95_us, Some(50_000));
        assert_eq!(samples.jitter_us, Some(11_000));
    }

    #[tokio::test]
    async fn loopback_measures_both_protocols_and_completes_the_transfer() {
        let link = check(None).await.unwrap();
        assert!(link.loopback);
        assert_eq!(link.tcp.received, COUNT);
        assert_eq!(link.udp.received, COUNT);
        assert!(link.upload_kbps.is_some());
        assert!(!link.udp_error);
    }

    #[tokio::test]
    async fn missing_udp_replies_preserve_the_tcp_measurement_and_recommend_fallback() {
        let mut pair = Pair::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let addr = pair.address().unwrap();
        // Keep the real UDP socket open but never read it.
        let other = UdpSocket::bind(SocketAddr::new(addr.ip(), 0)).await.unwrap();
        let _silent = std::mem::replace(&mut pair.udp, other);
        let (link, ()) = tokio::try_join!(probe(addr), pair.serve(addr.ip())).unwrap();
        assert_eq!(link.udp_sent, COUNT);
        assert_eq!(link.udp.received, 0);
        assert!(link.udp.p95_us.is_none());
        assert_eq!(link.tcp.received, COUNT);
        assert!(link.prefer_tcp());
    }

    #[tokio::test]
    async fn unrelated_listener_never_receives_a_load_trial() {
        let other = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
        let addr = other.local_addr().unwrap();
        let (result, ()) = tokio::join!(probe(addr), async {
            let (mut tcp, _) = other.accept().await.unwrap();
            let mut magic = [0; 8];
            tcp.read_exact(&mut magic).await.unwrap();
            assert_eq!(&magic, HELLO);
            tcp.write_all(&[0; 24]).await.unwrap();
            assert_eq!(tcp.read(&mut magic).await.unwrap(), 0);
        });
        assert!(result.is_err());
    }
}
