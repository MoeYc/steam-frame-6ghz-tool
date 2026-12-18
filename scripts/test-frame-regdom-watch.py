#!/usr/bin/env python3
"""Exercise the deployed watcher with a fake radio and clock."""

import contextlib
import errno
import fcntl
import importlib.util
import io
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import Mock, call, patch


SCRIPT = Path(__file__).resolve().parents[1] / "assets/frame-regdom-watch.py"
spec = importlib.util.spec_from_file_location("frame_regdom_watch", SCRIPT)
watch = importlib.util.module_from_spec(spec)
with patch.object(sys, "dont_write_bytecode", True):
    spec.loader.exec_module(watch)

BOOT = "01234567-0123-4567-89ab-0123456789ab"
INVOCATION = "0123456789abcdef0123456789abcdef"


class FrameRegdomWatchTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.logs = self.directory / "logs"
        self.logs.mkdir()
        self.watcher = watch.Watcher(self.directory, BOOT, INVOCATION)

    def test_periodic_drift_is_repaired_after_phy_reregistration(self):
        with patch.object(watch, "iw", side_effect=[
            "global\ncountry US:\nphy#0 (self-managed)\ncountry US:",
            "global\ncountry US:\nphy#1 (self-managed)\ncountry CN:",
            "",
            "global\ncountry US:\nphy#1 (self-managed)\ncountry US:",
        ]) as iw, patch.object(watch, "uptime", return_value=10):
            self.assertEqual(self.watcher.check(True), (float("inf"), False))
            self.assertEqual(self.watcher.check(True), (5, False))
            self.assertEqual(self.watcher.check(False), (float("inf"), False))
        self.assertEqual(iw.call_args_list, [call("get"), call("get"), call("set", "US"), call("get")])
        history = (self.logs / "watcher.log").read_text()
        self.assertIn(f"{INVOCATION} 2 REQUEST_US global=US phy#1=CN", history)
        self.assertIn(f"{INVOCATION} 3 REPAIRED global=US phy#1=US", history)

    def test_consecutive_repairs_log_each_request_and_readback(self):
        drift = ("US", "phy#1", "CN")
        repaired = ("US", "phy#1", "US")
        with patch.object(watch, "regions", side_effect=[drift, repaired] * 2), \
                patch.object(watch, "iw") as iw, patch.object(watch, "uptime") as uptime:
            for now in (10, 20):
                uptime.return_value = now
                self.assertEqual(self.watcher.check(False), (watch.CHECK_INTERVAL, False))
                uptime.return_value += watch.CHECK_INTERVAL
                self.assertEqual(self.watcher.check(False), (float("inf"), False))
        self.assertEqual(iw.call_args_list, [call("set", "US")] * 2)
        history = (self.logs / "watcher.log").read_text().splitlines()
        self.assertEqual([line.split(f"{INVOCATION} ")[1] for line in history], [
            "1 REQUEST_US global=US phy#1=CN",
            "2 REPAIRED global=US phy#1=US",
            "3 REQUEST_US global=US phy#1=CN",
            "4 REPAIRED global=US phy#1=US",
        ])

    def test_read_failures_back_off_and_recover_without_writes(self):
        with patch.object(watch, "iw", return_value="global\ncountry US:") as iw:
            retries = [self.watcher.check(False) for _ in range(7)]
        self.assertEqual(retries, [(delay, True) for delay in (5, 10, 20, 40, 60, 60, 60)])
        self.assertEqual(iw.call_args_list, [call("get")] * 7)
        history = (self.logs / "watcher.log").read_text()
        self.assertEqual(history.count("READ_FAILED"), 1)
        with patch.object(watch, "uptime", return_value=200), \
             patch.object(watch, "iw", return_value="global\ncountry US:\nphy#12\ncountry US:"):
            self.assertEqual(self.watcher.check(False), (float("inf"), False))
        self.assertIn("VERIFIED global=US phy#12=US", (self.logs / "watcher.log").read_text())

    def test_regions_selects_the_current_phy_by_header(self):
        for phys, selected in [
            ("phy#12\ncountry US:", ("phy#12", "US")),
            ("phy#0\ncountry CN:\nphy#12 (self-managed)\ncountry US:", ("phy#12", "US")),
            ("phy#12 (self-managed)\ncountry CN:\nphy#0\ncountry US:", ("phy#12", "CN")),
            ("phy#0\ncountry US:\nphy#12\ncountry US:", None),
            ("phy#0 (self-managed)\ncountry US:\nphy#12 (self-managed)", None),
            ("phy#0\ncountry US:\nphy#12 (self-managed)", None),
            ("phy#abc\ncountry US:", None),
        ]:
            with self.subTest(phys=phys), patch.object(watch, "iw", return_value=f"global\ncountry US:\n{phys}"):
                if selected is None:
                    with self.assertRaises(ValueError):
                        watch.regions()
                else:
                    self.assertEqual(watch.regions(), ("US", *selected))

    def test_reservations_survive_restart_and_use_boot_clock(self):
        with patch.object(watch, "uptime") as elapsed, patch.object(watch.time, "time") as wall:
            for stamp in (100, 130, 220):
                elapsed.return_value, wall.return_value = stamp, 10000 + stamp
                self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 0)
            elapsed.return_value, wall.return_value = 221, 20000
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 3479)
            elapsed.return_value, wall.return_value = 3700, 8000
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 0)

    def test_full_reboots_ignore_previous_quota_even_with_clock_rollback(self):
        state = self.directory / "regdom-watch.attempts"
        state.write_text("".join(f"10000 {BOOT} {t}\n" for t in (10, 40, 130)))
        with patch.object(watch, "uptime", return_value=10), \
             patch.object(watch.time, "time", return_value=9000), \
             patch.object(watch, "regions", return_value=("US", "phy#1", "00")), \
             patch.object(watch, "iw") as iw:
            for index in range(10):
                boot = f"01234567-0123-4567-89ab-{index:012x}"
                watcher = watch.Watcher(self.directory, boot, INVOCATION)
                self.assertEqual(watcher.check(False), (5, False))
                self.assertEqual(state.read_text(), f"9000 {boot} 10\n")
            self.assertEqual(iw.call_args_list, [call("set", "US")] * 10)

    def test_failed_writes_survive_service_restarts_and_window_rolls(self):
        with patch.object(watch, "uptime") as elapsed, \
             patch.object(watch, "regions", return_value=("00", "phy#1", "US")), \
             patch.object(watch, "iw", side_effect=OSError("radio busy")) as iw:
            for now, delay in [(0, 0), (5, 25), (29, 1), (30, 0), (35, 85), (119, 1),
                               (120, 0), (125, 3475), (3599, 1), (3600, 0), (3605, 25)]:
                elapsed.return_value = now
                watcher = watch.Watcher(self.directory, BOOT, f"{now:032x}")
                self.assertEqual(watcher.check(False), (delay, True) if delay else (5, False))
                self.assertEqual(watcher.last[0], "LIMITED" if delay else "WRITE_FAILED")
            self.assertEqual(iw.call_count, 4)

    def test_readback_success_resets_backoff_but_never_refunds_quota(self):
        drift = ("US", "phy#0", "00")
        healthy = ("US", "phy#0", "US")
        with patch.object(watch, "uptime") as elapsed, patch.object(watch, "iw") as iw, \
             patch.object(watch, "regions") as regions:
            for now, sample, delay in [(10, drift, 5), (15, drift, 25), (40, drift, 5),
                                       (45, healthy, float("inf")), (50, drift, 5),
                                       (55, healthy, float("inf")), (60, drift, 3550)]:
                elapsed.return_value = now
                regions.return_value = sample
                self.assertEqual(self.watcher.check(False)[0], delay)
            self.assertEqual(iw.call_count, 3)

    def test_fractional_restart_cannot_shorten_minimum_gap(self):
        with patch.object(watch, "uptime") as elapsed:
            elapsed.return_value = 10.9
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 0)
            elapsed.return_value = 15.1
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT, verified_at=14), 1)
            elapsed.return_value = 16
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT, verified_at=14), 0)

    def test_invalid_boot_records_block_writes_without_replacement(self):
        state = self.directory / "regdom-watch.attempts"
        with patch.object(watch, "uptime", return_value=10), \
             patch.object(watch, "regions", return_value=("US", "phy#1", "00")), \
             patch.object(watch, "iw") as iw:
            for line in (f"1000 {BOOT} 11", f"1000 {BOOT} -9999", "1000 " + "-" * 36 + " 2"):
                state.write_text(line)
                watcher = watch.Watcher(self.directory, BOOT, INVOCATION)
                self.assertEqual(watcher.check(False), (60, True))
                self.assertEqual(watcher.last[0], "STATE_ERROR")
                self.assertEqual(state.read_text(), line)
            iw.assert_not_called()

    def test_reservation_failure_never_writes_to_radio(self):
        with patch.object(watch, "uptime", return_value=10), \
             patch.object(watch, "regions", return_value=("US", "phy#0", "00")), \
             patch.object(watch.os, "fsync", side_effect=OSError(errno.ENOSPC, "disk full")), \
             patch.object(watch, "iw") as iw:
            self.assertEqual(self.watcher.check(False), (60, True))
            iw.assert_not_called()
            self.assertEqual(list(self.directory.glob(".regdom-watch.attempts.*")), [])

    def test_cooldown_coalesces_events_without_polling_or_skipping_health(self):
        clock = 0
        sock, arm = Mock(), Mock()
        sock.recvfrom.side_effect = [(b"change", (0, 0)), BlockingIOError]

        def wait(readable, _writable, _errors):
            nonlocal clock
            if clock == 0:
                self.assertEqual(arm.call_args, call(1800))
                clock = 1
                return [sock], [], []
            if clock == 1:
                self.assertEqual(readable, [42])
                self.assertEqual(arm.call_args, call(60))
            else:
                self.assertEqual(arm.call_args, call(1800))
            clock = arm.call_args.args[0]
            return [42], [], []

        with patch.object(watch, "uptime", side_effect=lambda: clock), \
             patch.object(watch.select, "select", side_effect=wait), patch.object(watch.os, "read"), \
             patch.object(self.watcher, "check", side_effect=[(3600, True), (3540, True),
                                                              StopIteration]) as check, \
             self.assertRaises(StopIteration):
            self.watcher.run(sock, 42, arm)
        self.assertEqual(check.call_args_list, [call(False), call(False), call(True)])

    def test_legacy_reservations_migrate_and_corruption_blocks_radio_write(self):
        state = self.directory / "regdom-watch.attempts"
        state.write_text("10000\n10005\n10010\n")
        with patch.object(watch, "uptime", return_value=200), \
             patch.object(watch.time, "time", return_value=10020):
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 3580)
        self.assertIn(f"10000 {BOOT} 180", state.read_text())
        with patch.object(watch, "uptime", return_value=201), \
             patch.object(watch.time, "time", return_value=1):
            self.assertEqual(watch.reserve_attempt(self.directory, BOOT), 3579)
        state.write_text("damaged\n")
        with patch.object(watch, "regions", return_value=("00", "phy#1", "US")), \
             patch.object(watch, "uptime", return_value=200), patch.object(watch, "iw") as iw:
            self.assertEqual(self.watcher.check(False), (60, True))
        iw.assert_not_called()
        self.assertEqual(state.read_text(), "damaged\n")
        self.assertIn("STATE_ERROR", (self.logs / "watcher.log").read_text())

    def test_export_lock_falls_back_to_stderr_and_logs_remain_bounded(self):
        active = self.logs / "watcher.log"
        active.write_bytes(b"x" * watch.LOG_LIMIT)
        self.watcher.log("INFO", "START", "boot")
        self.assertLess(active.stat().st_size, watch.LOG_LIMIT)
        self.assertEqual((self.logs / "watcher.log.1").stat().st_size, watch.LOG_LIMIT)
        fd = watch.os.open(self.logs, watch.os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_SH)
            stderr = io.StringIO()
            with contextlib.redirect_stderr(stderr):
                self.watcher.log("WARN", "READ_FAILED", "missing radio")
        finally:
            watch.os.close(fd)
        event, warning = stderr.getvalue().splitlines()
        self.assertTrue(event.endswith(f"{INVOCATION} 2 READ_FAILED missing radio"))
        self.assertIn("[WARN] watcher log write failed", warning)
        self.assertNotIn("READ_FAILED", active.read_text())

    def test_log_write_failure_keeps_successful_readback_in_journal(self):
        stderr = io.StringIO()
        with patch.object(watch, "uptime", return_value=200), \
             patch.object(watch, "regions", return_value=("US", "phy#12", "US")), \
             patch.object(watch, "append_log", side_effect=OSError(errno.ENOSPC, "disk full")), \
             contextlib.redirect_stderr(stderr):
            self.assertEqual(self.watcher.check(True), (float("inf"), False))

        event, warning = stderr.getvalue().splitlines()
        self.assertTrue(event.endswith(f"[INFO] watcher-v2 {INVOCATION} 1 VERIFIED global=US phy#12=US"))
        self.assertIn("[WARN] watcher log write failed", warning)
        self.assertIn("disk full", warning)

    def test_log_rotation_keeps_only_four_bounded_files(self):
        log_limit = 16
        with patch.object(watch, "LOG_LIMIT", log_limit):
            for index in range(6):
                watch.append_log(self.directory, bytes([ord("0") + index]) * log_limit)
            actual = {path.name: path.read_bytes() for path in self.logs.iterdir()}
        self.assertEqual(actual, {
            "watcher.log": b"5" * log_limit,
            "watcher.log.1": b"4" * log_limit,
            "watcher.log.2": b"3" * log_limit,
            "watcher.log.3": b"2" * log_limit,
        })

    def test_log_and_reservation_reject_symlinks(self):
        protected = self.directory / "outside-state"
        protected.write_text("keep this")
        (self.logs / "watcher.log").symlink_to(protected)
        with self.assertRaises(ValueError):
            watch.append_log(self.directory, b"new log line")

        (self.directory / "regdom-watch.attempts").symlink_to(protected)
        with patch.object(watch, "uptime", return_value=200), self.assertRaises(ValueError):
            watch.reserve_attempt(self.directory, BOOT)
        self.assertEqual(protected.read_text(), "keep this")

    def test_preflight_reads_the_radio_without_starting_watcher(self):
        arm_timer = Mock()
        with patch.object(sys, "argv", ["-", "--check-listener"]), \
             patch.object(watch.Path, "read_text", return_value=BOOT), \
             patch.object(watch, "boot_timer", return_value=contextlib.nullcontext((42, arm_timer))), \
             patch.object(watch, "uptime", return_value=100), patch.object(watch.os, "access", return_value=True), \
             patch.object(watch.socket, "AF_NETLINK", create=True), \
             patch.object(watch.socket, "socket") as socket, patch.object(watch, "subscribe") as subscribe, \
             patch.object(watch, "iw", return_value="global\ncountry 00:\nphy#12 (self-managed)\ncountry 00:\n") as iw, \
             patch.object(watch, "Watcher") as watcher, patch.object(watch, "notify_ready") as notify:
            self.assertEqual(watch.main(), 0)
        subscribe.assert_called_once_with(socket.return_value.__enter__.return_value)
        arm_timer.assert_called_once_with(100 + watch.HEALTH_INTERVAL)
        iw.assert_called_once_with("get")
        watcher.assert_not_called()
        notify.assert_not_called()

    def test_preflight_reports_radio_read_timeout(self):
        stderr = io.StringIO()
        timeout = watch.subprocess.TimeoutExpired(["iw", "reg", "get"], 2)
        with patch.object(sys, "argv", ["-", "--check-listener"]), \
             patch.object(watch.Path, "read_text", return_value=BOOT), \
             patch.object(watch, "boot_timer", return_value=contextlib.nullcontext((42, Mock()))), \
             patch.object(watch, "uptime", return_value=100), patch.object(watch.os, "access", return_value=True), \
             patch.object(watch.socket, "AF_NETLINK", create=True), patch.object(watch.socket, "socket"), \
             patch.object(watch, "subscribe"), patch.object(watch, "iw", side_effect=timeout), \
             contextlib.redirect_stderr(stderr):
            self.assertEqual(watch.main(), 1)
        self.assertIn("timed out", stderr.getvalue())

    def test_event_burst_and_overflow_are_coalesced_before_sampling(self):
        class EndSimulation(Exception):
            pass

        clock = 0
        checks = []

        def sample(periodic):
            checks.append((clock, periodic))
            if periodic:
                raise EndSimulation
            return float("inf"), False

        sock = Mock()
        timer_fd, arm_timer = 42, Mock()
        sock.recvfrom.side_effect = [
            OSError(errno.ENOBUFS, "overrun"), *[(b"event", (0, 0))] * 32, BlockingIOError,
        ]

        def select_socket(readable, _writable, _errors):
            nonlocal clock
            if clock == 0:
                self.assertEqual(readable, [timer_fd, sock])
                clock = 1
                return [sock], [], []
            if clock == 1:
                self.assertEqual(readable, [timer_fd])
                self.assertEqual(arm_timer.call_args, call(5))
            clock = arm_timer.call_args.args[0]
            return [timer_fd], [], []

        with patch.object(watch, "uptime", side_effect=lambda: clock), \
             patch.object(watch.select, "select", side_effect=select_socket), \
             patch.object(watch.os, "read"), \
             patch.object(self.watcher, "check", side_effect=sample), self.assertRaises(EndSimulation):
            self.watcher.run(sock, timer_fd, arm_timer)
        self.assertEqual(checks, [(0, False), (5, False), (1800, True)])
        self.assertEqual(sock.recvfrom.call_count, 33)
        self.assertIn("EVENT_LOSS", (self.logs / "watcher.log").read_text())

    def test_resume_runs_overdue_check_without_a_wireless_event(self):
        clock = 100
        resumed_at = clock + watch.HEALTH_INTERVAL + 60
        timer_fd, arm_timer = 42, Mock()
        sock = Mock()

        def resume(readable, _writable, _errors):
            nonlocal clock
            self.assertEqual(readable, [timer_fd, sock])
            arm_timer.assert_called_once_with(clock + watch.HEALTH_INTERVAL)
            clock = resumed_at
            return [timer_fd], [], []

        with patch.object(watch, "uptime", side_effect=lambda: clock), \
             patch.object(watch.select, "select", side_effect=resume), \
             patch.object(watch.os, "read") as read, \
             patch.object(self.watcher, "check", side_effect=[(float("inf"), False), StopIteration]) as check, \
             self.assertRaises(StopIteration):
            self.watcher.run(sock, timer_fd, arm_timer)

        self.assertEqual(check.call_args_list, [call(False), call(True)])
        self.assertEqual(clock, resumed_at)
        read.assert_called_once_with(timer_fd, 8)
        sock.recvfrom.assert_not_called()

    @unittest.skipUnless(sys.platform == "linux", "requires Linux timerfd")
    def test_absolute_boot_timer_becomes_readable_for_an_expired_deadline(self):
        with watch.boot_timer() as (timer_fd, arm_timer):
            arm_timer(watch.uptime())
            self.assertEqual(watch.select.select([timer_fd], [], [], 1)[0], [timer_fd])
            self.assertEqual(int.from_bytes(watch.os.read(timer_fd, 8), sys.byteorder), 1)

    def test_subscription_uses_only_regulatory_and_device_events(self):
        def attr(kind, data):
            return watch.ATTR.pack(watch.ATTR.size + len(data), kind) + data + bytes((-len(data)) % 4)

        names = (b"regulatory", b"config", b"scan", b"mlme", b"vendor")
        groups = b"".join(attr(i, attr(1, name + b"\0") + attr(2, watch.struct.pack("=I", 10 + i)))
                          for i, name in enumerate(names))
        body = bytes(4) + attr(7, groups)
        netlink = watch.HEADER.pack(watch.HEADER.size + len(body), watch.GENL_ID_CTRL, 0, 1, 0)
        sock = Mock()
        sock.recvfrom.return_value = (netlink + body, (0, 0))
        watch.subscribe(sock)
        self.assertEqual(sock.setsockopt.call_args_list, [
            call(watch.SOL_NETLINK, watch.NETLINK_ADD_MEMBERSHIP, 10),
            call(watch.SOL_NETLINK, watch.NETLINK_ADD_MEMBERSHIP, 11),
        ])
        sock.setblocking.assert_called_once_with(False)


if __name__ == "__main__":
    unittest.main()
