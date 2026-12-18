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
    pair: Option<Arc<pair::Pairing>>,
    port: u16,
    task: JoinHandle<()>,
}

impl Drop for Console {
    fn drop(&mut self) { self.task.abort(); }
}

impl Console {
    /// Redeem a private one-time deployment ticket on a fresh machine.
    /// On restart an existing enrollment always wins over an obsolete ticket.
    pub async fn join_group(&self,ticket:&str)->io::Result<()> {
        let pair=self.pair.as_ref().ok_or_else(||io::Error::other("pairable console required"))?;
        pair.enroll_from(ticket).await.map_err(|code|io::Error::other(format!("automatic enrollment failed ({code})")))
    }

    pub fn port(&self) -> u16 { self.port }

    /// Hold this handle for the lifetime of the console. No public bind option.
    pub async fn start(port: u16, key: Key, nodes: Vec<Node>) -> io::Result<Self> {
        Self::listen(port,key,nodes,None,None,None).await
    }

    /// Discover opt-in SSH forwards from an operator-controlled directory.
    pub async fn discover(port:u16,key:Key,nodes:Vec<Node>,directory:std::path::PathBuf)->io::Result<Self> {
        std::fs::create_dir_all(&directory)?;
        Self::listen(port,key,nodes,Some(directory.canonicalize()?),None,None).await
    }

    /// Enable short-lived invitations for a single Launch node. Only the
    /// encrypted peer transport binds to the node's private voter interface.
    pub async fn pairable(port:u16,key:Key,node:Node,directory:std::path::PathBuf,pair_port:u16)->io::Result<Self> {
        std::fs::create_dir_all(&directory)?;
        Self::listen(port,key,vec![node],Some(directory.canonicalize()?),Some(pair_port),None).await
    }

    /// A stable, loopback-only front door on the operator's workstation.
    /// Enroll from the browser with a single-use code from the primary.
    pub async fn portal(port:u16,key:Key,directory:std::path::PathBuf)->io::Result<Self> {
        let portal=pair::Portal::open(directory,&key)?;
        Self::listen(port,key,Vec::new(),None,None,Some(portal)).await
    }

    async fn listen(port:u16,key:Key,nodes:Vec<Node>,directory:Option<std::path::PathBuf>,pair_port:Option<u16>,portal:Option<Arc<pair::Portal>>)->io::Result<Self> {
        if (nodes.is_empty() && directory.is_none() && portal.is_none()) || nodes.len()>32 || nodes.iter().any(|n|n.name.trim().is_empty() || n.name.len()>96) {
            return Err(io::Error::other("expected 1 to 32 named nodes"));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST,port)).await?;
        let port = listener.local_addr()?.port();
        let nodes:Vec<_> = nodes.into_iter().map(Arc::new).collect();
        let transport=match pair_port {
            Some(p)=>Some(pair::Pairing::open(nodes[0].clone(),p).await?),
            None=>None,
        };
        let pair=transport.as_ref().map(|(p,_)|p.clone());
        let task = tokio::spawn(async move {
            let mut samples = JoinSet::new();
            for node in &nodes {
                if matches!(node.source,Source::Local(_)) {
                    samples.spawn(logging::observe(node.clone()));
                }
            }
            let pairing=transport.map(|(pair,listener)| {
                samples.spawn(pair.clone().run(listener));
                pair
            });
            if pairing.is_none() {
                for node in nodes.iter() {
                    if matches!(&node.source,Source::Local(l) if l.world) {
                        samples.spawn(launch::paths::monitor(node.clone()));
                    }
                }
            }
            let registry=Arc::new(Mutex::new(Arc::new(nodes.clone())));
            if let Some(dir)=directory {
                let target=registry.clone();
                samples.spawn(async move {
                    loop {
                        let path=dir.clone();
                        let mut list=nodes.clone();
                        if let Ok(Ok(entries))=tokio::task::spawn_blocking(move ||paired(&path)).await {
                            for node in entries {
                                if list.len()>=32 {break}
                                if !list.iter().any(|n|n.name==node.name) {list.push(Arc::new(node));}
                            }
                        }
                        *target.lock().unwrap()=Arc::new(list);
                        tokio::time::sleep(Duration::from_secs(3)).await;
                    }
                });
            }
            let digest = Sha256::digest(key.0.as_bytes());
            let handler = async_http_handler(move |r| {
                let mut nodes=registry.lock().unwrap().clone();
                let pairing=pairing.clone();
                let portal=portal.clone();
                if let Some(pair)=&pairing {
                    let links=pair.nodes();
                    if !links.is_empty() {
                        let mut merged=vec![nodes[0].clone()];
                        merged.extend(links.into_iter().map(Arc::new));
                        for n in nodes.iter().skip(1) {
                            if merged.len()<32 && !merged.iter().any(|x|x.name==n.name) {merged.push(n.clone())}
                        }
                        nodes=Arc::new(merged);
                    }
                }
                async move {
                    let reply = route(&r,&nodes,&digest,pairing.as_ref(),portal.as_ref()).await.unwrap_or_else(|code|Response::new(code));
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
                        let work = crate::edge_http::serve_http_connection(socket,addr,handler.clone(),16384,signal.clone(),crate::edge_http::Traffic::Management(|reply|
                            reply.headers.iter().any(|(name,_)|name=="X-Infinite-Archive")));
                        jobs.spawn(async move { let _ = timeout(Duration::from_secs(35),work).await; });
                    }
                }
            }
        });
        Ok(Self {port,task,pair})
    }
}

async fn route(r: &Request, nodes: &[Arc<Node>], digest: &[u8],pairing:Option<&Arc<pair::Pairing>>,portal:Option<&Arc<pair::Portal>>) -> Result<Response,u16> {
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
            "/pair.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("pair.mjs").as_slice())),
            "/wizard.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("wizard.mjs").as_slice())),
            "/planning.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("planning.mjs").as_slice())),
            "/host.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("host.mjs").as_slice())),
            "/quick.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("quick.mjs").as_slice())),
            "/health.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("health.mjs").as_slice())),
            "/releases.mjs" => return Ok(Response::bytes(200,"text/javascript; charset=utf-8",include_bytes!("releases.mjs").as_slice())),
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
    if let Some(p)=portal {
        if let Some((port,key))=&p.starter {
            if r.path!="/api/releases" {
                let path=r.path.strip_prefix("/api/").ok_or(403u16)?;
                let post=r.method=="POST";
                if post && r.header("origin").is_none() {return Err(403)}
                let numbered=path.split_once('/').is_some_and(|(i,a)|i.len()<=2 && i.parse::<u8>().is_ok()
                    && if post {matches!(a,"live"|"preview"|"save")} else {matches!(a,"state"|"log"|"incidents")});
                let allowed=if post { matches!(path,"check"|"deploy"|"pair/extend"|"pair/unlink") }
                    else {r.method=="GET" && matches!(path,"nodes"|"pair/info")};
                if !allowed && !(numbered && (post || r.method=="GET")) {return Err(403)}
                let body=r.body_utf8().map_err(|_|400u16)?;
                let approved;
                let body=if path=="pair/extend" {
                    let info=timeout(Duration::from_secs(3),relay(*port,key,"GET","pair/info","")).await.map_err(|_|504u16)??;
                    if info.contains(r#""ticketed":true"#) {
                        let url=pair::admission_probe(body)?;
                        let request=format!("GET {url} HTTP/1.1\r\nHost: 127.0.0.1:8922\r\nConnection: close\r\n\r\n");
                        let proof=timeout(Duration::from_secs(2),loopback(8922,request)).await.map_err(|_|422u16)?.map_err(|_|422u16)?;
                        if proof.len()!=77 || !proof.is_ascii() {return Err(422)}
                        approved=format!("{proof}\n{body}");
                        &approved
                    } else {body}
                } else {body};
                let mut data=timeout(Duration::from_secs(32),relay(*port,key,&r.method,path,body)).await.map_err(|_|504u16)??;
                if path=="pair/info" {
                    if !data.starts_with('{') || !data.contains(r#""hub":0,"#) || !data.contains(r#""extra":false,"#) {return Err(409)}
                    data.insert_str(1,r#""starter":true,"#);
                }
                return Ok(if post {Response::text(200,data)} else {Response::json(200,data)})
            }
        }
        return match (r.method.as_str(),r.path.as_str()) {
            ("GET","/api/releases")=>Ok(Response::json(200,p.releases(None).await?)),
            ("POST","/api/releases") if r.header("origin").is_some()=>
                Ok(Response::json(202,p.releases(Some(r.body_utf8().map_err(|_|400u16)?)).await?)),
            ("GET","/api/pair/info")=>Ok(Response::json(200,p.info().await)),
            ("GET","/api/nodes")=>Ok(Response::json(200,p.names())),
            ("POST","/api/pair/join")=>Ok(Response::text(200,p.join(r.body_utf8().map_err(|_|400u16)?).await?)),
            (method,path)=>{
                let (id,op)=path.strip_prefix("/api/").and_then(|v|v.split_once('/')).ok_or(403u16)?;
                if !matches!((method,op),("GET","state"|"log"|"incidents")|("POST","live"|"preview"|"save")) {return Err(403)}
                let index=id.parse::<usize>().map_err(|_|403u16)?;
                let data=p.request(index,op,r.body_utf8().map_err(|_|400u16)?).await?;
                Ok(if matches!(op,"state"|"log"|"incidents") {Response::json(200,data)} else {Response::text(200,data)})
            }
        }
    }
    if matches!(r.path.as_str(),"/api/archive"|"/api/archive-block") {
        if r.method!="POST" || r.header("origin").is_none() {return Err(403)}
        let Some(Source::Local(local))=nodes.first().map(|n|&n.source) else {return Err(403)};
        let site=local.station.as_ref().ok_or(409u16)?;
        let body=r.body_utf8().map_err(|_|400u16)?;
        if body.len()>80 {return Err(400)}
        let stable=match r.header("x-infinite-archive") {
            Some("stable")=>true,
            None=>false,
            _=>return Err(400),
        };
        if crate::machine::status().bulk_kbps==0 {
            return Ok(Response::new(429).with_header("Retry-After","2"))
        }
        let response=if r.path=="/api/archive" {
            Response::text(200,site.capture(body,stable).await?)
        } else {
            Response::bytes(200,"application/octet-stream",site.block(body,stable)?)
        };
        return Ok(response.with_header("X-Infinite-Archive",if stable {"stable"} else {"fixed"}))
    }
    if r.path=="/api/seed" && r.method=="POST" {
        return Ok(Response::text(200,pair::seed(r.body_utf8().map_err(|_|400u16)?)?));
    }
    if r.path=="/api/pair/info" && r.method=="GET" {
        return Ok(Response::json(200,pairing.map_or_else(||"null".to_owned(),|p|p.info())));
    }
    if let Some(action)=r.path.strip_prefix("/api/pair/") {
        if r.method!="POST" {return Err(405)}
        let input=r.body_utf8().map_err(|_|400u16)?;
        let reply=pairing.ok_or(403u16)?.change(action,input).await?;
        return Ok(Response::text(200,reply));
    }
    if r.path=="/api/nodes" && r.method=="GET" {
        let list = nodes.iter().map(|n|json_quote(&n.name)).collect::<Vec<_>>().join(",");
        return Ok(Response::json(200,format!("[{list}]")));
    }
    if r.method=="POST" && matches!(r.path.as_str(),"/api/deploy"|"/api/check") {
        let body=r.body_utf8().map_err(|_|400u16)?;
        if pairing.is_some_and(|p|p.installed()) {return Err(409)}
        return launch::deploy(nodes,body,r.path=="/api/check").await.map(|s|Response::text(200,s));
    }
    let (index,action) = r.path.strip_prefix("/api/").and_then(|s|s.split_once('/')).ok_or(404u16)?;
    match (r.method.as_str(),action) {
        ("GET","state"|"log"|"incidents") => {},
        ("POST","live"|"save"|"preview") => {},
        ("POST","offer"|"validate"|"stage"|"verify"|"activate") if index=="local"=>{
            if pairing.is_some_and(|p|p.installed()) {return Err(409)}
            let Some(Source::Local(local))=nodes.first().map(|n|&n.source) else {return Err(403)};
            let data=local.setup(action,r.body_utf8().map_err(|_|400u16)?).await?;
            return Ok(Response::text(200,data));
        }
        _ => return Err(405),
    }
    let direct = index=="local";
    let i = if direct {0} else {index.parse::<usize>().map_err(|_|404u16)?};
    let node = nodes.get(i).ok_or(404u16)?;
    let body = r.body_utf8().map_err(|_|400u16)?;
    let result = match &node.source {
        Source::Local(local) if matches!(action,"live"|"save") && pairing.is_some() =>
            pairing.unwrap().manage(local.id,action,body).await?,
        Source::Local(local) => local.handle(action,body).await?,
        Source::Managed(id) if !direct =>pairing.ok_or(403u16)?.manage(*id,action,body).await?,
        Source::Paired(peer) if !direct =>peer.call(action,body).await?,
        Source::Tunnel { port,key } if !direct =>
            timeout(Duration::from_secs(3),forward(*port,key,action,body)).await.map_err(|_|504u16)??,
        _ => return Err(403),
    };
    Ok(if matches!(action,"state"|"log"|"incidents") {Response::json(200,result)} else {Response::text(200,result)})
}

// No redirects, DNS, client-provided targets or peer-to-peer recursion.
pub(super) async fn forward(port: u16,key: &Key,action: &str,body: &str) -> Result<String,u16> {
    relay(port,key,if matches!(action,"state"|"log"|"incidents") {"GET"} else {"POST"},&format!("local/{action}"),body).await
}

pub(super) async fn relay(port:u16,key:&Key,method:&str,path:&str,body:&str)->Result<String,u16>{
    let request = format!("{method} /api/{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",key.expose(),body.len());
    loopback(port,request).await
}

async fn loopback(port:u16,request:String)->Result<String,u16> {
    let mut socket=TcpStream::connect((std::net::Ipv4Addr::LOCALHOST,port)).await.map_err(|_|502u16)?;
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
        Some(c @ (400|409|422|423|500|503)) => Err(c),
        _ => Err(502),
    }
}

fn paired(dir:&std::path::Path)->io::Result<Vec<Node>> {
    let mut nodes=Vec::new();
    for entry in std::fs::read_dir(dir)?.take(256).flatten() {
        let path=entry.path();
        if path.extension().and_then(|e|e.to_str())!=Some("peer") ||
            !entry.file_type().is_ok_and(|t|t.is_file()) ||
            !entry.metadata().is_ok_and(|m|m.len()<=256) {continue}
        let Some(name)=path.file_stem().and_then(|s|s.to_str()).filter(|s|!s.trim().is_empty() && s.len()<=96) else {continue};
        let Ok(text)=std::fs::read_to_string(path.as_path()) else {continue};
        let parts=text.split_whitespace().collect::<Vec<_>>();
        if let [port,secret]=parts.as_slice() {
            if let (Ok(port),Ok(key))=(port.parse::<u16>(),Key::parse(secret)) {
                if port!=0 {nodes.push(Node::tunnel(name,port,key));}
            }
        }
    }
    nodes.sort_by(|a,b|a.name.cmp(&b.name));
    Ok(nodes)
}
