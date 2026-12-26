use super::*;
use std::{fs, io::{Read, Write}, path::{Path, PathBuf}};
use crate::{DeploymentProfile as Profile, UnifiedEdgeConfig};

fn profile(c: &UnifiedEdgeConfig) -> io::Result<Profile> {
    Profile::new(c.worker_threads.get(), c.capacity.total_cpu_millicores,
        Some(c.capacity.total_egress_kbps), c.capacity.safe_cpu_watermark_bps)
        .map_err(io::Error::other)
}

fn read(path: &Path) -> io::Result<Option<String>> {
    let meta = match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    if !meta.is_file() || meta.len() > 16384 {
        return Err(io::Error::other("expected a small regular deployment profile"));
    }
    let mut data = String::new();
    fs::File::open(path)?.take(16385).read_to_string(&mut data)?;
    if data.len() > 16384 { return Err(io::Error::other("deployment profile too large")); }
    Ok(Some(data))
}

fn replace(path: &Path, data: &str, valid:impl FnOnce()->bool) -> io::Result<bool> {
    let temp = path.with_extension(format!("{:016x}.tmp", getrandom::u64().map_err(|_| io::Error::other("random"))?));
    let mut file = fs::File::create_new(&temp)?;
    let result = (|| {
        file.write_all(data.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if !valid() {return Ok(false)}
        fs::rename(&temp, path)?;
        Ok(true)
    })();
    if !matches!(result,Ok(true)) { let _ = fs::remove_file(temp); }
    result
}

pub(super) struct Saved {
    path: PathBuf,
    original: Option<String>,
    current: Profile,
    pending: Profile,
    ceiling: u16,
    required_cpu: u64,
    minimum_kbps: u64,
    pub(super) revision: u64,
}

impl Saved {
    pub(super) fn runtime_log(&self,id:u32) -> crate::diagnostics::RunLog {
        let root=self.path.with_file_name(format!("runtime-node-{id}"));
        crate::diagnostics::RunLog::new(crate::diagnostics::Component::Server,Some(root))
    }

    pub(super) fn launch(&mut self, config: &mut UnifiedEdgeConfig, apply: bool) -> Result<(),u16> {
        if read(&self.path).map_err(|_|500u16)? != self.original {return Err(409)}
        self.pending.apply(config);
        if apply {self.current=self.pending;}
        Ok(())
    }

    pub(super) fn json(&self) -> String {
        let values = |p: Profile| {
            let (workers, cpu, net, margin) = p.values();
            format!("[{workers},{cpu},{},{margin}]", net.unwrap())
        };
        format!(r#""running":{},"next":{},"ceiling":{},"cpuFloor":{},"netFloor":{},"version":"{}""#,
            values(self.current), values(self.pending), self.ceiling, self.required_cpu, self.minimum_kbps, self.revision)
    }

    #[cfg(test)]
    pub(super) fn update(&mut self, cmd: &str, persist: bool) -> Result<String,u16> {
        self.checked(cmd,persist,||true)
    }

    pub(super) fn checked(&mut self, cmd:&str, persist:bool, valid:impl FnOnce()->bool)->Result<String,u16> {
        let (rev, data) = cmd.split_once('\n').ok_or(400u16)?;
        if rev != self.revision.to_string() { return Err(409); }
        let input = data.parse::<Profile>().map_err(|_| 400u16)?;
        let (threads, cpu, net, margin) = input.values();
        let net = net.or(self.pending.values().2).unwrap();
        if cpu > 1_000_000 || net > 1_000_000_000 || margin > self.ceiling
            || !crate::node_limits::permitted(threads, cpu, net) {
            return Err(422);
        }
        if u64::from(net) < self.minimum_kbps || u64::from(cpu)*u64::from(margin)/10000 < self.required_cpu {
            return Err(422);
        }
        let next = Profile::new(threads, cpu, Some(net), margin).map_err(|_| 400u16)?;
        if persist {
            if read(&self.path).map_err(|_| 500u16)? != self.original { return Err(409); }
            let data = next.to_string();
            if !replace(&self.path,&data,valid).map_err(|_|500u16)? {return Err(503)}
            self.original = Some(data);
            self.pending = next;
            self.revision = self.revision.wrapping_add(1);
        }
        Ok(next.to_string())
    }
}

/// Read before starting the host. Each node gets a separate, operator-owned
/// deployment file. No addresses, session keys or game files are serialized.
pub struct Prepared {
    pub(super) id: u32,
    pub(super) saved: Saved,
}

impl Prepared {
    pub fn load(dir: impl AsRef<Path>, config: &mut UnifiedEdgeConfig) -> io::Result<Self> {
        Self::prepare(dir,config,0,1)
    }

    /// Also enforce the map manifest's minimum safe CPU and egress on edits.
    pub fn load_world(dir: impl AsRef<Path>, world: &mut crate::quorum::world::Config) -> io::Result<Self> {
        let cpu = world.maps.iter().map(|m|u64::from(m.demand.cpu_millicores)).sum();
        let net: u64 = world.maps.iter().map(|m|u64::from(m.demand.egress_kbps)).sum();
        Self::prepare(dir,&mut world.edge,cpu,net.max(1))
    }

    fn prepare(dir: impl AsRef<Path>, config: &mut UnifiedEdgeConfig, required_cpu: u64, required_net: u64) -> io::Result<Self> {
        let mut bounded = config.clone();
        crate::node_limits::constrain(&mut bounded);
        let bps = u64::from(bounded.capacity.safe_egress_watermark_bps);
        if bps==0 {return Err(io::Error::other("invalid egress safety margin"))}
        let minimum_kbps = (required_net*10000).div_ceil(bps);
        let id = config.node_id.0;
        let ceiling = bounded.capacity.safe_cpu_watermark_bps;
        fs::create_dir_all(dir.as_ref())?;
        let path = dir.as_ref().canonicalize()?.join(format!("infinite-deploy-node-{id}.toml"));
        let original = read(&path)?;
        let mut candidate = bounded;
        if let Some(text) = &original {
            text.parse::<Profile>().map_err(io::Error::other)?.apply(&mut candidate);
        }
        crate::node_limits::constrain(&mut candidate);
        if u64::from(candidate.capacity.safe_cpu_ceiling_mcpu()) < required_cpu ||
            u64::from(candidate.capacity.total_egress_kbps) < minimum_kbps {
            return Err(io::Error::other("insufficient capacity for the configured host"));
        }
        let current = profile(&candidate)?;
        let revision = getrandom::u64().map_err(|_| io::Error::other("random"))?;
        *config = candidate;
        Ok(Self { id, saved: Saved { path, original, current, pending: current, ceiling, required_cpu, minimum_kbps, revision } })
    }
}
