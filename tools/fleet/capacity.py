"""Yield optional browser checks to login, serving and backup work on Linux."""
import os
from pathlib import Path
import subprocess
import time

PROC=Path("/proc")
GROUPS=Path("/sys/fs/cgroup")
START_MIB=1280
STOP_MIB=512


class Deferred(Exception):
    def __init__(self,reason,**values):
        super().__init__(reason)
        self.report=dict(stage="capacity",reason=reason,**values)


def cache_credit(folder,remaining):
    # Only estimate clean file pages. Counters can overlap: double subtraction
    # is conservative. Never apply this credit to host MemAvailable.
    try:
        fields=dict(row.split() for row in (folder/"memory.stat").read_text().splitlines())
        def count(name):
            value=int(fields[name])
            if value<0:
                raise ValueError("negative memory counter")
            return value
        protected=sum(count(key) for key in
                      ("shmem","file_mapped","file_dirty","file_writeback","unevictable"))
        clean=min(count("file")-protected,count("active_file")+count("inactive_file"))
        # Retain one third for a hot working set. At least half of the
        # reported headroom must already be free, even under a hard limit.
        return max(0,min(clean*2//3,512<<20,remaining))
    except (OSError,KeyError,ValueError):
        return 0


def memory():
    # Re-evaluate each ancestor independently. A parent slice may run out
    # before the resource service, even with ample host memory.
    lines=(PROC/"meminfo").read_text().splitlines()
    free=next(int(row.split()[1])*1024 for row in lines if row.startswith("MemAvailable:"))
    if (GROUPS/"cgroup.controllers").exists():
        for row in (PROC/"self/cgroup").read_text().splitlines():
            if not row.startswith("0::/"):
                continue
            folder=GROUPS/row[4:].lstrip("/")
            if ".." in folder.parts:
                raise ValueError("cgroup outside visible hierarchy")
            # A namespaced cgroup mount can have a limited root as well.
            while True:
                try:
                    limit=(folder/"memory.max").read_text().strip()
                except FileNotFoundError:
                    limit="max"
                if limit!="max":
                    if full_pressure(folder/"memory.pressure")>=1:
                        raise Deferred("reclaim")
                    remaining=int(limit)-int((folder/"memory.current").read_text())
                    free=min(free,remaining+cache_credit(folder,remaining))
                if folder==GROUPS:
                    break
                folder=folder.parent
            break
    return max(0,free//(1024*1024))


def pressure(name):
    return full_pressure(PROC/"pressure"/name)


def full_pressure(path):
    try:
        rows=path.read_text().splitlines()
    except FileNotFoundError:
        return 0
    for line in rows:
        if line.startswith("full "):
            fields=dict(field.split("=") for field in line.split()[1:])
            return float(fields["avg10"])
    return 0


def ticks():
    # Per-CPU counters cover just the CPUs available to this process.
    allowed=os.sched_getaffinity(0)
    total=busy=nice=steal=0
    for line in (PROC/"stat").read_text().splitlines():
        if not line.startswith("cpu"):
            break
        key,*values=line.split()
        if key.startswith("cpu") and key[3:].isdigit() and int(key[3:]) in allowed:
            spans=list(map(int,values[:8]))
            total+=sum(spans)
            busy+=sum(spans)-spans[3]
            nice+=spans[1]
            steal+=spans[7]
    if not total:
        raise ValueError("no CPU counters")
    return total,busy,nice,steal


class Watch:
    def __init__(self):
        self.last=None
        self.streak=0

    def sample(self,running=False,*,cpu_limit=75):
        try:
            free=memory()
            need=STOP_MIB if running else START_MIB
            if free<need:
                raise Deferred("memory",availableMiB=free,requiredMiB=need)
            if pressure("memory")>=1:
                raise Deferred("reclaim")
            if pressure("io")>=5:
                raise Deferred("io")
            current=ticks()
            previous,self.last=self.last,current
            if not previous:
                return False
            total,busy,nice,steal=[a-b for a,b in zip(current,previous)]
            if total<=0:
                raise Deferred("measurement")
            # The browser and preview are niced. Do not mistake their own
            # user time for foreground work and abort a healthy 3D frame.
            used=max(0,busy-(nice if running else 0))
            reason=None
            if 100*steal>=12*total:
                reason="steal"
            elif 100*used>=(85 if running else cpu_limit)*total:
                reason="cpu"
            self.streak=self.streak+1 if reason else 0
            if self.streak>=3:
                raise Deferred(reason)
            return bool(reason)
        except (OSError,ValueError,IndexError,KeyError,StopIteration) as error:
            raise Deferred("measurement") from error


def admit(*,cpu_limit=75,interval=.35):
    guard=Watch()
    guard.sample()
    while True:
        # A single quiet interval is sufficient. The third busy interval
        # raises Deferred instead of waiting while a recovery point ages.
        time.sleep(interval)
        if not guard.sample(cpu_limit=cpu_limit):
            return guard


def window():
    # Briefly stagger a launch behind a backup flush. Do not hold an
    # upgrade waiting on a transfer or retry a failed browser journey.
    for delay in (.5,1,2,2,None):
        try:
            return admit()
        except Deferred as error:
            if delay is None or error.report["reason"]!="io":
                raise
            time.sleep(delay)


def communicate(proc,data,guard,limit=115):
    deadline=time.monotonic()+limit
    while True:
        left=deadline-time.monotonic()
        if left<=0:
            raise subprocess.TimeoutExpired("node",limit)
        try:
            return proc.communicate(data,timeout=min(left,1))
        except subprocess.TimeoutExpired:
            data=None
            guard.sample(running=True)
