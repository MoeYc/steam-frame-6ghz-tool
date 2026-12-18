#!/usr/bin/python3
# Managed by Steam Frame 6 GHz Tool. Do not edit in place.

from contextlib import contextmanager
import ctypes
import datetime
import errno
import fcntl
import math
import os
from pathlib import Path
import re
import select
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import time


HEALTH_INTERVAL = 1800
CHECK_INTERVAL = 5
MAX_READ_RETRY = 60
WRITE_WINDOW = 3600
WRITE_LIMIT = 3
# Minimum gaps after 0, 1 or 2 unverified attempts in this boot.
WRITE_GAPS = (CHECK_INTERVAL, 30, 90)
LOG_LIMIT = 131072
NETLINK_GENERIC = 16
SOL_NETLINK = 270
NETLINK_ADD_MEMBERSHIP = 1
GENL_ID_CTRL = 0x10
TFD_TIMER_ABSTIME = 1
HEADER = struct.Struct("=IHHII")
ATTR = struct.Struct("=HH")
COUNTRY = re.compile(r"country ([A-Z0-9]{2}):")
PHY_NAME = re.compile(r"phy#[0-9]+")
BOOT_ID = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")
INVOCATION_ID = re.compile(r"[0-9a-f]{32}")


def uptime():
    return time.clock_gettime(time.CLOCK_BOOTTIME)


class Timespec(ctypes.Structure):
    _fields_ = [("seconds", ctypes.c_long), ("nanoseconds", ctypes.c_long)]


class Itimerspec(ctypes.Structure):
    _fields_ = [("interval", Timespec), ("value", Timespec)]


@contextmanager
def boot_timer():
    # Use libc for timerfd on Python 3.8–3.12 as well as newer releases.
    libc = ctypes.CDLL(None, use_errno=True)
    create = libc.timerfd_create
    create.argtypes = (ctypes.c_int, ctypes.c_int)
    set_time = libc.timerfd_settime
    set_time.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.POINTER(Itimerspec),
                         ctypes.POINTER(Itimerspec))

    fd = create(time.CLOCK_BOOTTIME, os.O_CLOEXEC)
    if fd == -1:
        error = ctypes.get_errno()
        raise OSError(error, f"timerfd_create: {os.strerror(error)}")

    def arm(deadline):
        seconds, nanoseconds = divmod(math.ceil(deadline * 1_000_000_000), 1_000_000_000)
        spec = Itimerspec(Timespec(), Timespec(seconds, nanoseconds))
        if set_time(fd, TFD_TIMER_ABSTIME, ctypes.byref(spec), None) == -1:
            error = ctypes.get_errno()
            raise OSError(error, f"timerfd_settime: {os.strerror(error)}")

    try:
        yield fd, arm
    finally:
        os.close(fd)


def attributes(data):
    while data:
        length, kind = ATTR.unpack_from(data)
        if not ATTR.size <= length <= len(data):
            raise ValueError("invalid netlink attribute length")
        yield kind & 0x3fff, data[ATTR.size:length]
        data = data[(length + 3) & ~3:]


def subscribe(sock):
    family = b"nl80211\0"
    request = struct.pack("=BBH", 3, 1, 0)  # CTRL_CMD_GETFAMILY
    request += ATTR.pack(ATTR.size + len(family), 2) + family  # CTRL_ATTR_FAMILY_NAME
    request += bytes((-len(request)) % 4)
    sock.bind((0, 0))
    sock.settimeout(5)
    sock.sendto(HEADER.pack(HEADER.size + len(request), GENL_ID_CTRL, 1, 1, 0)
                + request, (0, 0))
    reply, sender = sock.recvfrom(65536)
    length, kind, _, sequence, _ = HEADER.unpack_from(reply)
    if sender[0] != 0 or sequence != 1 or not HEADER.size + 4 <= length <= len(reply):
        raise ValueError("invalid generic netlink family reply")
    if kind == 2:  # NLMSG_ERROR
        error = -struct.unpack_from("=i", reply, HEADER.size)[0]
        raise OSError(error, os.strerror(error))
    if kind != GENL_ID_CTRL:
        raise ValueError("unexpected generic netlink family reply")
    fields = dict(attributes(reply[HEADER.size + 4:length]))
    groups = {}
    for _, group in attributes(fields.get(7, b"")):  # CTRL_ATTR_MCAST_GROUPS
        entry = dict(attributes(group))
        groups[entry[1].rstrip(b"\0")] = struct.unpack("=I", entry[2])[0]
    if b"regulatory" not in groups:
        raise ValueError("nl80211 regulatory multicast group not found")
    sock.setsockopt(SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, groups[b"regulatory"])
    # Device/interface changes can accompany a driver reset or resume.
    if b"config" in groups:
        sock.setsockopt(SOL_NETLINK, NETLINK_ADD_MEMBERSHIP, groups[b"config"])
    sock.setblocking(False)


def notify_ready():
    address = os.environ["NOTIFY_SOCKET"]
    if address.startswith("@"):
        address = "\0" + address[1:]
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:
        sock.settimeout(2)
        sock.sendto(b"READY=1", address)


def iw(*args):
    try:
        return subprocess.run(
            ["/usr/bin/iw", "reg", *args], check=True, timeout=2,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace",
        ).stdout
    except subprocess.CalledProcessError as error:
        detail = " ".join(error.stderr.split())[:240]
        raise OSError(f"iw reg {args[0]} exited {error.returncode}: {detail}") from error


def regions():
    global_region = None
    phys = {}
    section = ""
    for line in iw("get").splitlines():
        line = line.strip()
        if line == "global":
            section = line
        elif line.startswith("phy#"):
            section, *flags = line.split()
            if PHY_NAME.fullmatch(section):
                phys[section] = ("(self-managed)" in flags, None)
        elif match := COUNTRY.match(line):
            if section == "global":
                global_region = match[1]
            elif section in phys:
                phys[section] = (phys[section][0], match[1])
    # Keep the same selection rule as the desktop reader. Select by header
    # before checking the country so an incomplete PHY can't hide ambiguity.
    self_managed = [name for name, (managed, _) in phys.items() if managed]
    candidates = self_managed or list(phys)
    if len(candidates) != 1:
        raise ValueError("missing or ambiguous regulatory PHY")
    phy = candidates[0]
    phy_region = phys[phy][1]
    if global_region is None or phy_region is None:
        raise ValueError(f"missing global or {phy} country")
    return global_region, phy, phy_region


def regular_file(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.geteuid():
        raise ValueError(f"unexpected private file: {path.name}")
    return info


def append_log(directory, line):
    logs = directory / "logs"
    fd = os.open(logs, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        # A diagnostic export may hold a shared lock. Fall back to the journal.
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        files = [logs / f"watcher.log{suffix}" for suffix in ("", ".1", ".2", ".3")]
        sizes = []
        for path in files:
            info = regular_file(path)
            if info and info.st_size > LOG_LIMIT:
                path.unlink()
                info = None
            sizes.append(info.st_size if info else 0)
        if sizes[0] + len(line) > LOG_LIMIT:
            files[-1].unlink(missing_ok=True)
            for source, dest in reversed(list(zip(files, files[1:]))):
                if source.exists():
                    source.replace(dest)
        with files[0].open("ab") as handle:
            handle.write(line)
    finally:
        os.close(fd)


def reserve_attempt(directory, boot_id, verified_at=-math.inf):
    lock = directory / "regdom-watch.attempts.lock"
    regular_file(lock)
    fd = os.open(lock, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        path = directory / "regdom-watch.attempts"
        info = regular_file(path)
        # Round reservations up so truncation cannot shorten a gap on restart.
        now = uptime()
        elapsed, stamp = int(now), math.ceil(now)
        wall = max(1, int(time.time()))
        records = []
        lines = []
        if info:
            if not 0 < info.st_size <= 512:
                raise ValueError("unexpected write reservation size")
            lines = path.read_text(encoding="ascii").splitlines()
            if not 0 < len(lines) <= WRITE_LIMIT:
                raise ValueError("unexpected number of write reservations")
            for line in lines:
                fields = line.split()
                if len(fields) not in (1, 3) or not re.fullmatch(r"[1-9][0-9]{0,11}", fields[0]):
                    raise ValueError("invalid regulatory write reservation")
                when = int(fields[0])
                if len(fields) == 3:
                    if not BOOT_ID.fullmatch(fields[1]) or not re.fullmatch(r"-?[0-9]{1,12}", fields[2]):
                        raise ValueError("invalid regulatory write reservation")
                    previous = int(fields[2])
                    # Negative stamps are possible after migrating legacy wall times.
                    if previous <= -WRITE_WINDOW:
                        raise ValueError("invalid regulatory boot time")
                    if fields[1] != boot_id:
                        continue
                    if previous > stamp:
                        raise ValueError("regulatory reservation is in the future")
                else:
                    # Only legacy rows lack boot identity. Convert once under the lock.
                    previous = stamp - max(0, wall - when)
                if elapsed - previous < WRITE_WINDOW:
                    records.append((when, previous))
        delay = 0
        if records:
            stamps = [t for _, t in records]
            if len(stamps) == WRITE_LIMIT:
                delay = WRITE_WINDOW + min(stamps) - elapsed
            else:
                # On service restart treat previous writes as unverified until
                # both regions have been observed as US. Never refund quota.
                pending = sum(t > verified_at for t in stamps)
                delay = max(0, max(stamps) + WRITE_GAPS[pending] - elapsed)
        if not delay:
            records.append((wall, stamp))
        data = "".join(f"{when} {boot_id} {stamp}\n" for when, stamp in records)
        if not info or data != "\n".join(lines) + "\n":
            # Publish the reservation before writing to the radio, even across restarts.
            with tempfile.NamedTemporaryFile(mode="w", dir=directory,
                                             prefix=".regdom-watch.attempts.", delete=False) as handle:
                tmp = Path(handle.name)
                try:
                    handle.write(data)
                    handle.flush()
                    os.fsync(handle.fileno())
                    tmp.replace(path)
                    parent = os.open(directory, os.O_RDONLY | os.O_DIRECTORY)
                    try:
                        os.fsync(parent)
                    finally:
                        os.close(parent)
                finally:
                    tmp.unlink(missing_ok=True)
        return delay
    finally:
        os.close(fd)


class Watcher:
    def __init__(self, directory, boot_id, invocation):
        self.directory = directory
        self.boot_id = boot_id
        self.invocation = invocation
        self.sequence = 0
        self.last = ""
        self.read_delay = CHECK_INTERVAL
        self.write_at = 0
        self.verified_at = -math.inf
        self.readback = False

    def log(self, level, event, detail):
        self.sequence += 1
        stamp = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        entry = f"{stamp} [{level}] watcher-v2 {self.invocation} {self.sequence} {event} {detail}"
        try:
            append_log(self.directory, (entry + "\n").encode())
        except (OSError, ValueError) as error:
            print(entry, file=sys.stderr)
            print(f"{stamp} [WARN] watcher log write failed ({self.invocation} "
                  f"#{self.sequence} {event}): {error}", file=sys.stderr)

    def report(self, level, event, detail, force=False):
        key = (event, detail)
        if self.last != key or force:
            self.log(level, event, detail)
        self.last = key

    def check(self, periodic):
        try:
            global_region, phy, phy_region = regions()
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            self.report("WARN", "READ_FAILED", str(error), periodic or self.readback)
            self.readback = False
            delay = self.read_delay
            self.read_delay = min(delay * 2, MAX_READ_RETRY)
            return delay, True
        self.read_delay = CHECK_INTERVAL
        detail = f"global={global_region} {phy}={phy_region}"
        if (global_region, phy_region) == ("US", "US"):
            self.report("INFO", "REPAIRED" if self.readback else "VERIFIED", detail, periodic)
            self.readback = False
            self.verified_at = uptime()
            self.write_at = 0
            return float("inf"), False
        if self.readback:
            self.report("WARN", "READBACK_MISMATCH", detail)
            self.readback = False
        remaining = self.write_at - uptime()
        if remaining > 0:
            if periodic or (self.last and self.last[0] in ("VERIFIED", "REPAIRED")):
                self.report("WARN", "DRIFT", detail, periodic)
            return remaining, True
        try:
            delay = reserve_attempt(self.directory, self.boot_id, self.verified_at)
        except (OSError, ValueError) as error:
            self.report("ERROR", "STATE_ERROR", f"{detail}; {error}", periodic)
            self.write_at = uptime() + MAX_READ_RETRY
            return MAX_READ_RETRY, True
        if delay:
            self.report("WARN", "LIMITED", f"{detail}; retry in {delay}s", periodic)
            self.write_at = uptime() + delay
            return delay, True
        self.report("INFO", "REQUEST_US", detail, force=True)
        try:
            iw("set", "US")
            self.readback = True
        except (OSError, subprocess.SubprocessError) as error:
            self.report("ERROR", "WRITE_FAILED", str(error), True)
        return CHECK_INTERVAL, False

    def event(self, sock):
        try:
            _, sender = sock.recvfrom(65536)
            return sender[0] == 0, False
        except OSError as error:
            if error.errno == errno.ENOBUFS:
                return True, True
            raise

    def run(self, sock, timer_fd, arm_timer):
        health_at = uptime() + HEALTH_INTERVAL
        retry_at = 0
        event_at = float("inf")
        event_allowed = 0
        loss_notice_at = 0
        event_loss = False
        while True:
            now = uptime()
            due = max(event_allowed, min(health_at, retry_at, event_at))
            if now >= due:
                periodic = now >= health_at
                if periodic:
                    health_at = now + HEALTH_INTERVAL
                if event_at != float("inf"):
                    # The fresh sample covers queued changes. Bound the drain
                    # under load and leave later changes available for the next check.
                    for _ in range(32):
                        try:
                            _, lost = self.event(sock)
                            event_loss |= lost
                        except BlockingIOError:
                            break
                if event_loss and now >= loss_notice_at:
                    self.log("WARN", "EVENT_LOSS", "netlink queue overflow; taking a fresh sample")
                    self.last = ""
                    loss_notice_at = now + MAX_READ_RETRY
                event_loss = False
                delay, backoff = self.check(periodic)
                now = uptime()
                retry_at = now + delay
                # Coalesce event storms during cooldown without adding polling
                # or deferring a scheduled health check for the entire hour.
                gap = min(delay, MAX_READ_RETRY) if backoff else CHECK_INTERVAL
                event_allowed = now + max(CHECK_INTERVAL, gap)
                event_at = float("inf")
                continue
            # An absolute CLOCK_BOOTTIME timer becomes readable after resume
            # if a deadline passed during suspend. Skip the socket while a
            # queued event is waiting for its check.
            arm_timer(due)
            readable = [timer_fd] if event_at != float("inf") else [timer_fd, sock]
            ready, _, _ = select.select(readable, [], [])
            if timer_fd in ready:
                os.read(timer_fd, 8)
            if sock not in ready:
                continue
            try:
                relevant, event_loss = self.event(sock)
            except BlockingIOError:
                continue
            if relevant:
                event_at = max(uptime(), event_allowed)


def main():
    check_only = sys.argv[1:] == ["--check-listener"]
    if sys.argv[1:] and not check_only:
        print("Usage: regdom-watch.py [--check-listener]", file=sys.stderr)
        return 2
    watcher = None
    try:
        if sys.version_info < (3, 8):
            raise ValueError("Python 3.8 or newer is required")
        boot_id = Path("/proc/sys/kernel/random/boot_id").read_text(encoding="ascii").strip()
        if not BOOT_ID.fullmatch(boot_id):
            raise ValueError("invalid boot ID")
        if not check_only:
            invocation = os.environ.get("INVOCATION_ID", "")
            if not INVOCATION_ID.fullmatch(invocation):
                raise ValueError("systemd invocation ID is unavailable")
            watcher = Watcher(Path(__file__).resolve().parent, boot_id, invocation)
            watcher.log("INFO", "START", f"boot={boot_id}")
        if not os.access("/usr/bin/iw", os.X_OK):
            raise FileNotFoundError("/usr/bin/iw is unavailable or not executable")
        with boot_timer() as (timer_fd, arm_timer), \
             socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, NETLINK_GENERIC) as sock:
            subscribe(sock)
            arm_timer(uptime() + HEALTH_INTERVAL)
            if check_only:
                regions()
            else:
                notify_ready()
                watcher.log("INFO", "READY", "regulatory event listener subscribed")
                watcher.run(sock, timer_fd, arm_timer)
    except (OSError, ValueError, KeyError, struct.error, subprocess.SubprocessError) as error:
        if watcher:
            watcher.log("ERROR", "STOP", str(error))
        else:
            print(f"[ERROR] Regulatory watcher: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
