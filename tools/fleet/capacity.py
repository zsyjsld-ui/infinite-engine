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


def memory():
    # MemAvailable covers the host. A service or its parent slice may run
    # out sooner. Treat the v2 hard limits conservatively, including cache.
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
                    remaining=int(limit)-int((folder/"memory.current").read_text())
                    free=min(free,remaining)
                if folder==GROUPS:
                    break
                folder=folder.parent
            break
    return max(0,free//(1024*1024))


def pressure(name):
    try:
        rows=(PROC/"pressure"/name).read_text().splitlines()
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

    def sample(self,running=False):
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
            elif 100*used>=(85 if running else 75)*total:
                reason="cpu"
            self.streak=self.streak+1 if reason else 0
            if self.streak>=3:
                raise Deferred(reason)
            return bool(reason)
        except (OSError,ValueError,IndexError,KeyError,StopIteration) as error:
            raise Deferred("measurement") from error


def admit():
    guard=Watch()
    guard.sample()
    while True:
        # A single quiet interval is sufficient. The third busy interval
        # raises Deferred instead of waiting while a recovery point ages.
        time.sleep(.35)
        if not guard.sample():
            return guard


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
