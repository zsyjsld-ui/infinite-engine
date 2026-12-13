use super::*;
use crate::{EdgeHttpRequest as Request,EdgeHttpResponse as Response,async_http_handler};
use sha2::{Digest,Sha256};
use tokio::{io::{AsyncReadExt,AsyncWriteExt},net::{TcpListener,TcpStream},sync::watch,task::JoinHandle,time::timeout};

#[derive(Clone)]
pub struct Key(String);
impl Key {
    pub fn generate() -> io::Result<Self> {
        let mut secret = [0;32];
        getrandom::fill(&mut secret).map_err(|_|io::Error::other("random"))?;
        Ok(Self(secret.iter().map(|x|format!("{x:02x}")).collect()))
    }

    pub fn parse(text: &str) -> io::Result<Self> {
        if text.len()!=64 || !text.bytes().all(|b|b.is_ascii_hexdigit()) {
            return Err(io::Error::other("expected 32 random bytes in hex"));
        }
        Ok(Self(text.to_ascii_lowercase()))
    }

    pub fn expose(&self) -> &str { &self.0 }
}

pub struct Console {
    port: u16,
    task: JoinHandle<()>,
}

impl Drop for Console {
    fn drop(&mut self) { self.task.abort(); }
}

impl Console {
    pub fn port(&self) -> u16 { self.port }

    /// Hold this handle for the lifetime of the console. No public bind option.
    pub async fn start(port: u16, key: Key, nodes: Vec<Node>) -> io::Result<Self> {
        if nodes.is_empty() || nodes.len()>32 || nodes.iter().any(|n|n.name.trim().is_empty() || n.name.len()>96) {
            return Err(io::Error::other("expected 1 to 32 named nodes"));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,port)).await?;
        let port = listener.local_addr()?.port();
        let nodes = Arc::new(nodes);
        let task = tokio::spawn(async move {
            let mut samples = JoinSet::new();
            for (i,node) in nodes.iter().enumerate() {
                if let Source::Local(Local { group: Some(_), .. }) = &node.source {
                    let all = nodes.clone();
                    samples.spawn(async move {
                        let Source::Local(local) = &all[i].source else {return};
                        let Some(group) = &local.group else {return};
                        loop {
                            let data = group.inspect().await.map(|sample|sample.map(|state|state.mark.sequence));
                            *local.replicas.lock().unwrap() = Some((Instant::now(),data));
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                    });
                }
            }
            let digest = Sha256::digest(key.0.as_bytes());
            let handler = async_http_handler(move |r| {
                let nodes = nodes.clone();
                async move {
                    let reply = route(&r,&nodes,&digest).await.unwrap_or_else(|code|Response::new(code));
                    reply.with_header("Cache-Control","no-store")
                        .with_header("Referrer-Policy","no-referrer")
                        .with_header("X-Content-Type-Options","nosniff")
                        .with_header("Content-Security-Policy","default-src 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'; form-action 'none'")
                        .with_header("Connection","close")
                }
            });
            let mut jobs = JoinSet::new();
            let (_stop,signal) = watch::channel(false);
            loop {
                tokio::select! {
                    _ = jobs.join_next(), if !jobs.is_empty() => {},
                    conn = listener.accept() => {
                        let Ok((socket,addr)) = conn else {break};
                        if jobs.len()>=48 { continue; }
                        let work = crate::edge_http::serve_http_connection(socket,addr,handler.clone(),16384,signal.clone());
                        jobs.spawn(async move { let _ = timeout(Duration::from_secs(8),work).await; });
                    }
                }
            }
        });
        Ok(Self {port,task})
    }
}

async fn route(r: &Request, nodes: &[Node], digest: &[u8]) -> Result<Response,u16> {
    let host = r.header("host").ok_or(403u16)?;
    let name = host.split_once(':').map_or(host, |(n,_)|n);
    if !matches!(name,"127.0.0.1"|"localhost") || r.query.is_some() ||
        ["host","origin","authorization","sec-fetch-site"].iter().any(|key|
            r.headers.iter().filter(|(k,_)|k.eq_ignore_ascii_case(key)).count()>1) {
        return Err(403);
    }
    if r.method=="GET" {
        match r.path.as_str() {
            "/" => return Ok(Response::html(200,include_str!("index.html"))),
            "/panel.css" => return Ok(Response::bytes(200,"text/css; charset=utf-8",include_bytes!("panel.css").as_slice())),
            "/panel.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("panel.mjs").as_slice())),
            _ => {}
        }
    }
    if r.header("origin").is_some_and(|o|o!=format!("http://{host}")) ||
        r.header("sec-fetch-site").is_some_and(|s|!matches!(s,"none"|"same-origin")) {
        return Err(403);
    }
    if r.bearer_token().is_none_or(|s|Sha256::digest(s.as_bytes())[..]!=*digest) {
        return Err(401);
    }
    if r.path=="/api/nodes" && r.method=="GET" {
        let list = nodes.iter().map(|n|json_quote(&n.name)).collect::<Vec<_>>().join(",");
        return Ok(Response::json(200,format!("[{list}]")));
    }
    let (index,action) = r.path.strip_prefix("/api/").and_then(|s|s.split_once('/')).ok_or(404u16)?;
    match (r.method.as_str(),action) {
        ("GET","state") => {},
        ("POST","live"|"save"|"preview") => {},
        _ => return Err(405),
    }
    let direct = index=="local";
    let i = if direct {0} else {index.parse::<usize>().map_err(|_|404u16)?};
    let node = nodes.get(i).ok_or(404u16)?;
    let body = r.body_utf8().map_err(|_|400u16)?;
    let result = match &node.source {
        Source::Local(local) => local.handle(action,body).await?,
        Source::Tunnel { port,key } if !direct =>
            timeout(Duration::from_secs(3),forward(*port,key,action,body)).await.map_err(|_|504u16)??,
        _ => return Err(403),
    };
    Ok(if action=="state" {Response::json(200,result)} else {Response::text(200,result)})
}

// No redirects, DNS, client-provided targets or peer-to-peer recursion.
async fn forward(port: u16,key: &Key,action: &str,body: &str) -> Result<String,u16> {
    let mut socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST,port)).await.map_err(|_|502u16)?;
    let method = if action=="state" {"GET"} else {"POST"};
    let request = format!("{method} /api/local/{action} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",key.expose(),body.len());
    socket.write_all(request.as_bytes()).await.map_err(|_|502u16)?;
    let mut reply = String::new();
    socket.take(32769).read_to_string(&mut reply).await.map_err(|_|502u16)?;
    if reply.len()>32768 { return Err(502); }
    let (head,content) = reply.split_once("\r\n\r\n").ok_or(502u16)?;
    let code = head.split_whitespace().nth(1).and_then(|s|s.parse::<u16>().ok());
    let length = head.lines().filter_map(|s|s.split_once(':')).find(|(k,_)|k.eq_ignore_ascii_case("content-length"));
    if length.and_then(|(_,v)|v.trim().parse::<usize>().ok())!=Some(content.len()) { return Err(502); }
    match code {
        Some(200) => Ok(content.to_owned()),
        Some(c @ (400|409|422|500|503)) => Err(c),
        _ => Err(502),
    }
}
