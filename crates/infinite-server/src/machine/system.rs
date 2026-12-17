//! Linux host counters complement game payload and worker duty. A shared
//! sampler runs off the simulation thread. Unsupported hosts keep the game
//! counters. Missing or stale samples are unknown, never a zero load.
#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct Reading {
    pub cpu: Option<u32>,
    pub tx: Option<u32>,
}

#[cfg(any(target_os = "linux",test))]
pub(super) mod linux {
    use super::Reading;
    #[derive(Default)]
    pub(super) struct Counters {
        cpu: Option<[u64;8]>,
        tx: Option<(String,u64)>,
        tcp: Option<(u64,u64)>,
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
            Self{cpu,tx,tcp:None}
        }

        // Match by field name. Fields before OutSegs vary between kernels.
        pub(super) fn tcp(mut self, snmp:&str)->Self {
            let mut lines=snmp.lines().filter_map(|s| s.strip_prefix("Tcp:"));
            self.tcp=(||{
                let mut out=None;
                let mut retry=None;
                let values=lines.next()?.split_whitespace();
                let mut numbers=lines.next()?.split_whitespace();
                for name in values {
                    let number=numbers.next()?;
                    match name {
                        "OutSegs"=>out=Some(number.parse().ok()?),
                        "RetransSegs"=>retry=Some(number.parse().ok()?),
                        _=>{}
                    }
                }
                Some((out?,retry?))
            })();
            self
        }

        pub(super) fn delta(&self,old:&Self,ms:u64)->Reading {
            if !(750..=3000).contains(&ms) {return Reading::default()}
            let s=self.interval(old,ms);
            Reading{cpu:s.busy,tx:s.tx}
        }

        pub(super) fn interval(&self,old:&Self,ms:u64)->super::Interval {
            if ms==0 {return Default::default()}
            // Count steal and time waiting on IO as unavailable capacity.
            let cpu=self.cpu.zip(old.cpu).and_then(|(now,was)| {
                let mut total=0u64;
                for (n,w) in now.into_iter().zip(was) {total=total.checked_add(n.checked_sub(w)?)?;}
                let busy=total-(now[3]-was[3]);
                let percent=|n:u64| n.checked_mul(100)?.checked_div(total).map(|p|p as u32);
                Some((percent(busy)?,percent(now[7]-was[7])?))
            });
            let tx=self.tx.as_ref().zip(old.tx.as_ref()).and_then(|((dev,n),(prev,b))| {
                if dev!=prev {return None}
                u32::try_from(n.checked_sub(*b)?.checked_mul(8)?.div_ceil(ms)).ok()
            });
            let tcp=self.tcp.zip(old.tcp).and_then(|((out,retry),(prev,was))|{
                Some((out.checked_sub(prev)?,retry.checked_sub(was)?))
            });
            super::Interval{busy:cpu.map(|x|x.0),steal:cpu.map(|x|x.1),tx,tcp}
        }
    }

    #[test]
    fn named_tcp_fields_and_independent_counter_resets() {
        let sample=|s:&str|Counters::default().tcp(s);
        let a=sample("Ip: unrelated\nTcp: RetransSegs Other OutSegs\nTcp: 31 -1 700");
        let b=sample("Tcp: OutSegs RetransSegs\nTcp: 1200 33");
        assert_eq!(b.interval(&a,200).tcp,Some((500,2)));
        assert_eq!(a.interval(&b,200).tcp,None);
        assert_eq!(b.interval(&sample("Tcp: OutSegs\nTcp: 3"),200).tcp,None);
        assert_eq!(b.interval(&sample("Tcp: OutSegs RetransSegs\nTcp: 1"),200).tcp,None);
    }

    #[test]
    fn only_default_device_and_consistent_intervals_count() {
        let sample=|stat,name:&str,bytes:u64|Counters::parse(stat,
            &format!("wg0 00000000 0 0001 0 0 80 00000000\n{name} 00000000 0 0003 0 0 10 00000000"),
            &format!("wg0: 0 0 0 0 0 0 0 0 8888888\n {name}: 0 0 0 0 0 0 0 0 {bytes}"));
        let first=sample("cpu 0 0 0 0 0 0 0 0", "eth0",200);
        let last=sample("cpu 60 0 15 20 0 0 0 5", "eth0",500200);
        let value=last.delta(&first,1000);
        assert_eq!((value.cpu,value.tx),(Some(80),Some(4000)));
        assert_eq!(last.interval(&first,1000).steal,Some(5));
        assert!(first.delta(&last,1000).tx.is_none());
        assert!(last.delta(&first,3100).cpu.is_none());
        assert!(last.delta(&sample("", "eth1",0),1000).tx.is_none());
        assert!(Counters::parse("","","").delta(&last,1000).cpu.is_none());
    }
}


#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Interval {
    pub busy: Option<u32>,
    pub steal: Option<u32>,
    pub tx: Option<u32>,
    pub tcp: Option<(u64, u64)>,
}

mod pressure;
pub(crate) use pressure::Protection;
mod watcher;
pub(crate) use watcher::{lease, snapshot, Lease};

pub(crate) fn read() -> Reading {
    snapshot().map(|s|s.mean).unwrap_or_default()
}
