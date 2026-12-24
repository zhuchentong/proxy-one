#!/usr/bin/env python3
"""engine_bench 多进程编排公共工具。

负责启动 echo / upstream / engine / client 角色进程、解析 start 事件、
采集引擎进程的 /proc 指标（RSS、FD、线程、CPU），并在退出时清理子进程。
"""
import json
import os
import socket
import subprocess
import threading
import time

DEFAULT_BINARY = os.path.join(
    os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))),
    "target",
    "release",
    "examples",
    "engine_bench",
)


def resolve_binary(path=None):
    binary = os.path.abspath(path) if path else DEFAULT_BINARY
    if not os.path.isfile(binary):
        raise SystemExit(f"找不到 engine_bench 二进制: {binary}")
    return binary


def reserve_closed_addr():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.bind(("127.0.0.1", 0))
    addr = f"127.0.0.1:{s.getsockname()[1]}"
    s.close()
    return addr


class RoleProcess:
    """一个长期运行的 engine_bench 角色进程，自动读取 start JSON 事件。"""

    def __init__(self, binary, args, log_path):
        self.log_path = log_path
        self.log_file = open(log_path, "w")
        self.start_info = {}
        self._ready = threading.Event()
        self._closed = False
        self.proc = subprocess.Popen(
            [binary] + args,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            bufsize=1,
        )
        self._reader = threading.Thread(target=self._read_stdout, daemon=True)
        self._reader.start()

    def _read_stdout(self):
        try:
            for line in self.proc.stdout:
                if self._closed:
                    break
                self.log_file.write(line)
                self.log_file.flush()
                if not self._ready.is_set():
                    try:
                        obj = json.loads(line)
                    except Exception:
                        continue
                    if obj.get("event") == "start":
                        self.start_info = obj
                        self._ready.set()
        finally:
            try:
                self.log_file.close()
            except Exception:
                pass

    def wait_start(self, timeout=15.0):
        deadline = time.monotonic() + timeout
        while not self._ready.is_set():
            if self.proc.poll() is not None:
                self._reader.join(timeout=1.0)
                raise RuntimeError(
                    f"角色进程提前退出 code={self.proc.returncode}，见 {self.log_path}"
                )
            if time.monotonic() >= deadline:
                self.kill()
                raise RuntimeError(f"等待角色启动超时，见 {self.log_path}")
            time.sleep(0.01)
        return self.start_info

    def stop(self, timeout=3.0):
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=timeout)
        self._closed = True
        self._reader.join(timeout=1.0)

    def kill(self):
        if self.proc.poll() is None:
            self.proc.kill()
            try:
                self.proc.wait(timeout=2.0)
            except Exception:
                pass
        self._closed = True
        self._reader.join(timeout=1.0)


def _read_proc_snapshot(pid):
    try:
        with open(f"/proc/{pid}/status", "r") as f:
            status = f.read()
        rss_kb = 0
        threads = 0
        for line in status.splitlines():
            if line.startswith("VmRSS:"):
                rss_kb = int(line.split()[1])
            elif line.startswith("Threads:"):
                threads = int(line.split()[1])
        with open(f"/proc/{pid}/stat", "r") as f:
            stat = f.read()
        tail = stat[stat.rfind(")") + 2:].split()
        utime = int(tail[11])
        stime = int(tail[12])
        try:
            fds = len(os.listdir(f"/proc/{pid}/fd"))
        except OSError:
            fds = 0
        ticks = os.sysconf("SC_CLK_TCK")
        cpu_s = (utime + stime) / float(ticks)
        return {
            "cpu_s": cpu_s,
            "rss_kb": rss_kb,
            "fds": fds,
            "threads": threads,
        }
    except Exception:
        return None


class ProcessSampler:
    """后台采样某个进程的 CPU/RSS/FD/线程峰值。"""

    def __init__(self, pid, interval=0.05):
        self.pid = pid
        self.interval = interval
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._samples = []
        self._t0 = None
        self._thread = threading.Thread(target=self._loop, daemon=True)

    def start(self):
        self._t0 = time.monotonic()
        snap = _read_proc_snapshot(self.pid)
        if snap:
            with self._lock:
                self._samples.append(snap)
        self._thread.start()
        return self

    def _loop(self):
        while not self._stop.is_set():
            snap = _read_proc_snapshot(self.pid)
            if snap:
                with self._lock:
                    self._samples.append(snap)
            self._stop.wait(self.interval)

    def stop(self):
        self._stop.set()
        self._thread.join(timeout=1.0)
        snap = _read_proc_snapshot(self.pid)
        if snap:
            with self._lock:
                self._samples.append(snap)
        return self.stats()

    def stats(self):
        elapsed = max(0.0, time.monotonic() - self._t0) if self._t0 else 0.0
        with self._lock:
            samples = list(self._samples)
        if not samples:
            return {
                "duration_s": round(elapsed, 3),
                "cpu_ms": 0.0,
                "cpu_pct": 0.0,
                "rss_kb_max": 0,
                "rss_kb_mean": 0.0,
                "fd_max": 0,
                "threads_max": 0,
                "samples": 0,
            }
        rss_values = [s["rss_kb"] for s in samples]
        cpu_delta = max(0.0, samples[-1]["cpu_s"] - samples[0]["cpu_s"])
        cpu_ms = cpu_delta * 1000.0
        return {
            "duration_s": round(elapsed, 3),
            "cpu_ms": round(cpu_ms, 3),
            "cpu_pct": round(cpu_delta / elapsed * 100.0, 2) if elapsed > 0 else 0.0,
            "rss_kb_max": max(rss_values),
            "rss_kb_mean": round(sum(rss_values) / len(rss_values), 1),
            "fd_max": max(s["fds"] for s in samples),
            "threads_max": max(s["threads"] for s in samples),
            "samples": len(samples),
        }


def read_jsonl(path):
    values = []
    if not os.path.isfile(path):
        return values
    with open(path) as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            try:
                values.append(json.loads(line))
            except Exception:
                continue
    return values


def run_client(binary, engine, target, scenario, args_list, json_out, log_path, timeout=None):
    cmd = [
        binary,
        "--role", "client",
        "--engine", engine,
        "--target", target,
        "--scenario", scenario,
        "--json-out", json_out,
    ] + args_list
    with open(log_path, "w") as log:
        proc = subprocess.run(
            cmd,
            stdout=log,
            stderr=subprocess.STDOUT,
            timeout=timeout,
        )
    records = read_jsonl(json_out)
    summary = next((x for x in records if x.get("event") == "summary"), None)
    recovery = next((x for x in records if x.get("event") == "recovery"), None)
    errors = [x for x in records if x.get("event") == "iteration" and x.get("failures", 0) > 0]
    if proc.returncode != 0:
        raise RuntimeError(
            f"client 退出码 {proc.returncode}，见 {log_path}"
        )
    if summary is None:
        raise RuntimeError(f"client 输出缺少 summary，见 {json_out}")
    return summary, recovery, errors


class Harness:
    """启动 echo + upstream(+s) + engine 并负责清理。"""

    def __init__(self, binary, out_dir, prefix, pins=None, engine_args=None,
                 upstream_modes=None):
        """
        pins: dict 可含 echo/upstream/engine/client 的 CPU 规格字符串
        upstream_modes: 列表，每项为 dict(mode=..., healthy_ms=..., unhealthy_ms=...)
        """
        self.binary = binary
        self.out_dir = out_dir
        self.prefix = prefix
        self.pins = pins or {}
        self.engine_args = list(engine_args or [])
        self.upstream_modes = upstream_modes or [{"mode": "normal"}]
        self.procs = []
        self.echo = None
        self.upstreams = []
        self.engine = None
        self.engine_addr = None
        os.makedirs(out_dir, exist_ok=True)

    def _args_with_pin(self, role, extra, pin_key):
        args = ["--role", role] + extra
        pin = self.pins.get(pin_key)
        if pin:
            args += ["--pin-cpu", str(pin)]
        return args

    def start(self, stats_out=None):
        log_base = os.path.join(self.out_dir, self.prefix)
        echo_args = self._args_with_pin("echo", [], "echo")
        p = RoleProcess(self.binary, echo_args, log_base + "_echo.log")
        info = p.wait_start()
        self.procs.append(p)
        self.echo = info["target"]

        for idx, mode in enumerate(self.upstream_modes):
            if mode.get("mode") == "closed":
                self.upstreams.append(reserve_closed_addr())
                continue
            extra = [
                "--upstream-mode", mode.get("mode", "normal"),
                "--flap-healthy-ms", str(mode.get("healthy_ms", 2000)),
                "--flap-unhealthy-ms", str(mode.get("unhealthy_ms", 2000)),
            ]
            up_args = self._args_with_pin("upstream", extra, "upstream")
            up = RoleProcess(
                self.binary, up_args, f"{log_base}_upstream{idx + 1}.log"
            )
            up_info = up.wait_start()
            self.procs.append(up)
            self.upstreams.append(up_info["upstream"])

        engine_extra = ["--listen", "127.0.0.1:0"]
        for addr in self.upstreams:
            engine_extra += ["--upstream", addr]
        if stats_out:
            engine_extra += ["--stats-out", stats_out, "--stats-interval-ms", "100"]
        engine_extra += self.engine_args
        engine_args = self._args_with_pin("engine", engine_extra, "engine")
        eng = RoleProcess(
            self.binary, engine_args, log_base + "_engine.log"
        )
        eng_info = eng.wait_start()
        self.procs.append(eng)
        self.engine = eng
        self.engine_addr = eng_info["listen"]
        return self

    def client_args(self):
        args = []
        pin = self.pins.get("client")
        if pin:
            args += ["--pin-cpu", str(pin)]
        return args

    def run_client(self, scenario, tag, args_list, timeout=None):
        log_base = os.path.join(self.out_dir, f"{self.prefix}_{tag}")
        json_out = log_base + ".jsonl"
        log_path = log_base + "_client.log"
        return run_client(
            self.binary,
            self.engine_addr,
            self.echo,
            scenario,
            self.client_args() + args_list,
            json_out,
            log_path,
            timeout=timeout,
        )

    def stop(self):
        for p in reversed(self.procs):
            p.stop()
        self.procs = []

    def kill(self):
        for p in reversed(self.procs):
            p.kill()
        self.procs = []
