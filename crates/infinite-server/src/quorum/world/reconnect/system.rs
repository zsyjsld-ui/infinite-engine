//! Linux host counters complement game payload and worker duty. A shared
//! sampler runs off the simulation thread. Unsupported hosts keep the game
//! counters. Missing or stale samples are unknown, never a zero load.
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct Reading {
    pub cpu: Option<u32>,
    pub tx: Option<u32>,
}

#[cfg(any(target_os = "linux",test))]
mod linux {
    use super::Reading;
    #[derive(Default)]
    pub(super) struct Counters {
        cpu: Option<[u64;8]>,
        tx: Option<(String,u64)>,
    }

    impl Counters {
        pub(super) fn parse(stat:&str,routes:&str,dev:&str)->Self {
            let cpu=stat.lines().next().and_then(|line| {
                let mut words=line.split_whitespace();
                if words.next()? != "cpu" {return None}
                let mut values=[0;8];
                for v in &mut values { *v=words.next()?.parse().ok()?; }
                Some(values)
            });
            // Observe the preferred IPv4 default device once. Summing bridge,
            // tunnel and physical counters would charge the same byte twice.
            let device=routes.lines().filter_map(|line| {
                let mut f=line.split_whitespace();
                let name=f.next()?;
                if name=="lo" || f.next()?!="00000000" {return None}
                let flags=u32::from_str_radix(f.nth(1)?,16).ok()?;
                let metric=f.nth(2)?.parse::<u64>().ok()?;
                (flags&1!=0 && f.next()?=="00000000").then_some((metric,name))
            }).min().map(|(_,name)|name);
            let tx=dev.lines().find_map(|line| {
                let (name,row)=line.rsplit_once(':')?;
                let name=name.trim();
                if Some(name)!=device {return None}
                Some((name.to_owned(),row.split_whitespace().nth(8)?.parse().ok()?))
            });
            Self{cpu,tx}
        }

        pub(super) fn delta(&self,old:&Self,ms:u64)->Reading {
            if !(750..=3000).contains(&ms) {return Reading::default()}
            // Count steal and time waiting on IO as unavailable capacity.
            let cpu=self.cpu.zip(old.cpu).and_then(|(now,was)| {
                let mut total=0u64;
                for (n,w) in now.into_iter().zip(was) {total=total.checked_add(n.checked_sub(w)?)?;}
                let busy=total-(now[3]-was[3]);
                Some((busy.checked_mul(100)?.checked_div(total)?) as u32)
            });
            let tx=self.tx.as_ref().zip(old.tx.as_ref()).and_then(|((dev,n),(prev,b))| {
                if dev!=prev {return None}
                u32::try_from(n.checked_sub(*b)?.checked_mul(8)?.div_ceil(ms)).ok()
            });
            Reading{cpu,tx}
        }
    }

    #[cfg(test)]
    #[test]
    fn only_default_device_and_consistent_intervals_count() {
        let sample=|stat,name:&str,bytes:u64|Counters::parse(stat,
            &format!("wg0 00000000 0 0001 0 0 80 00000000\n{name} 00000000 0 0003 0 0 10 00000000"),
            &format!("wg0: 0 0 0 0 0 0 0 0 8888888\n {name}: 0 0 0 0 0 0 0 0 {bytes}"));
        let first=sample("cpu 0 0 0 0 0 0 0 0", "eth0",200);
        let last=sample("cpu 60 0 15 20 0 0 0 5", "eth0",500200);
        let value=last.delta(&first,1000);
        assert_eq!((value.cpu,value.tx),(Some(80),Some(4000)));
        assert!(first.delta(&last,1000).tx.is_none());
        assert!(last.delta(&first,3100).cpu.is_none());
        assert!(last.delta(&sample("", "eth1",0),1000).tx.is_none());
        assert!(Counters::parse("","","").delta(&last,1000).cpu.is_none());
    }
}

#[cfg(all(target_os="linux",not(test)))]
pub(super) fn read()->Reading {
    use std::{sync::Mutex,time::{Instant,Duration}};
    use linux::Counters;
    struct Cache {
        previous:Option<(Instant,Counters)>,
        latest:Reading,
        pending:bool,
    }
    static CACHE:Mutex<Cache>=Mutex::new(Cache{previous:None,latest:Reading{tx:None,cpu:None},pending:false});
    let mut c=CACHE.lock().unwrap();
    let age=c.previous.as_ref().map_or(Duration::MAX,|(at,_)|at.elapsed());
    if !c.pending && age>=Duration::from_secs(1) {
        c.pending=true;
        tokio::task::spawn_blocking(|| {
            let read=|file|std::fs::read_to_string(file).unwrap_or_default();
            let raw=Counters::parse(&read("/proc/stat"),&read("/proc/net/route"),&read("/proc/net/dev"));
            let at=Instant::now();
            let mut cache=CACHE.lock().unwrap();
            cache.latest=cache.previous.as_ref().map_or(Reading::default(),
                |(start,old)|raw.delta(old,at.duration_since(*start).as_millis() as u64));
            cache.previous=Some((at,raw));
            cache.pending=false;
        });
    }
    if age>Duration::from_secs(3) {Reading::default()} else {c.latest}
}

#[cfg(any(not(target_os="linux"),test))]
pub(super) fn read()->Reading {Reading::default()}
