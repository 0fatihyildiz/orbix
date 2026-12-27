#!/usr/bin/env python3
"""Measure Orbix on this machine and write the performance page.

`just bench-publish` runs in release mode and writes
``docs/next/website/src/content/docs/performance.mdx`` plus ``ja`` and
``zh-cn`` copies from one template with the same numbers and the hardware
they were measured on:

- render scaling: the synthetic full-frame time (server pane surface plus
  client composition) with 1, 4, and 16 panes, from an ignored release test;
- API latency: p50 and p95 of ``pane list`` over the unix socket, 200 calls,
  one connection each, the way the CLI talks to the server;
- idle CPU: the share of one core a server with 10 idle panes uses over 10 s.

Measurements take well under two minutes once the release build exists; the
build itself is the slow part on a small machine. The script is hermetic: it
starts its own server under a temporary directory and removes it afterwards.
It runs on Linux only: the hardware and CPU numbers come from ``/proc`` and
the server is reached over a unix socket.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BINARY = ROOT / "target" / "release" / "orbix"
DOCS = ROOT / "docs" / "next" / "website" / "src" / "content" / "docs"
LATENCY_CALLS = 200
IDLE_PANES = 10
IDLE_SECONDS = 10
RENDER_PANES = (1, 4, 16)
# Medians this close together across pane counts are within the run-to-run noise
# of the measurement; the page says how close they are instead of assuming it.
NOISE_MS = 1.0

RENDER_NOTES = {
    "": (
        "The medians differ by at most {spread} ms across pane counts, within the noise of this measurement; fixed per-frame work dominates.",
        "The medians differ by {spread} ms across pane counts, more than the noise of this measurement; per-pane work shows at this scale.",
    ),
    "ja": (
        "ペイン数が変わっても中央値の差は最大 {spread} ms で、測定のノイズの範囲内です。フレームごとの固定処理が支配的です。",
        "ペイン数が変わると中央値は {spread} ms 変わり、測定のノイズを超えています。この規模ではペインごとの処理が効いています。",
    ),
    "zh-cn": (
        "在不同窗格数量下中位数相差至多 {spread} ms，处于本次测量的噪声范围内;每帧的固定开销占主导。",
        "在不同窗格数量下中位数相差 {spread} ms，超出了本次测量的噪声;在这个规模下每个窗格的开销已经可见。",
    ),
}


def run(args: list[str], *, env: dict[str, str] | None = None, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        args,
        cwd=ROOT,
        env={**os.environ, **(env or {})},
        check=check,
        capture_output=True,
        text=True,
    )


def build_release() -> None:
    print("building the release binary and test target (slow on small machines)", flush=True)
    run(["cargo", "build", "--release", "--locked"])
    run([
        "cargo",
        "test",
        "--release",
        "--locked",
        "--bin",
        "orbix",
        "--no-run",
    ])


def render_scaling() -> list[dict]:
    output = run([
        "cargo",
        "test",
        "--release",
        "--locked",
        "--bin",
        "orbix",
        "bench_publish_render_scaling",
        "--",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]).stdout
    # libtest prints the test name on the same line as the test's output.
    match = re.search(r"RENDER_SCALING_JSON=(\{.*\})", output)
    if not match:
        raise SystemExit("render scaling benchmark printed no JSON line")
    return json.loads(match.group(1))["frames"]


class Server:
    """A release server under a scratch directory, reached over its unix socket."""

    def __init__(self, scratch: Path):
        self.scratch = scratch
        self.config = scratch / "config"
        self.state = scratch / "state"
        self.runtime = scratch / "runtime"
        self.socket = self.runtime / "orbix.sock"
        for path in (self.config / "orbix", self.state, self.runtime):
            path.mkdir(parents=True, exist_ok=True)
        (self.config / "orbix" / "config.toml").write_text("onboarding = false\n")
        env = {
            "XDG_CONFIG_HOME": str(self.config),
            "XDG_STATE_HOME": str(self.state),
            "XDG_RUNTIME_DIR": str(self.runtime),
            "ORBIX_SOCKET_PATH": str(self.socket),
            "SHELL": "/bin/sh",
        }
        for key in ("ORBIX_CLIENT_SOCKET_PATH", "ORBIX_ENV", "ORBIX_PANE_ID", "ORBIX_TOKEN", "ORBIX_STARTUP_CWD", "ORBIX_SESSION"):
            env[key] = ""
        self.log = (scratch / "server.log").open("w+")
        self.process = subprocess.Popen(
            [str(BINARY), "server"],
            cwd=scratch,
            env={**{k: v for k, v in os.environ.items() if k not in env}, **{k: v for k, v in env.items() if v}},
            stdout=self.log,
            stderr=self.log,
        )
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            if self.socket.exists():
                try:
                    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as probe:
                        probe.connect(str(self.socket))
                    return
                except OSError:
                    pass
            if self.process.poll() is not None:
                self.log.seek(0)
                raise SystemExit(f"server exited early:\n{self.log.read()}")
            time.sleep(0.05)
        raise SystemExit("server socket did not appear")

    def request(self, method: str, params: dict | None = None) -> dict:
        line = json.dumps({"id": f"bench-{method}", "method": method, "params": params or {}}) + "\n"
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as stream:
            stream.connect(str(self.socket))
            stream.sendall(line.encode())
            buffer = b""
            while not buffer.endswith(b"\n"):
                chunk = stream.recv(65536)
                if not chunk:
                    break
                buffer += chunk
        response = json.loads(buffer.decode().splitlines()[0])
        if "error" in response:
            raise SystemExit(f"{method} failed: {response['error']}")
        return response["result"]

    def cpu_seconds(self) -> float:
        with open(f"/proc/{self.process.pid}/stat") as stat:
            fields = stat.read().rsplit(")", 1)[1].split()
        ticks = os.sysconf("SC_CLK_TCK")
        return (int(fields[11]) + int(fields[12])) / ticks

    def stop(self) -> None:
        if self.process.poll() is None:
            try:
                self.request("server.stop")
            except (OSError, SystemExit):
                self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        self.log.close()


def api_latency(server: Server) -> dict:
    samples = []
    for _ in range(LATENCY_CALLS):
        started = time.perf_counter()
        server.request("pane.list")
        samples.append((time.perf_counter() - started) * 1000)
    samples.sort()
    return {
        "calls": LATENCY_CALLS,
        "p50_ms": samples[len(samples) // 2],
        "p95_ms": samples[(len(samples) - 1) * 95 // 100],
    }


def idle_cpu(server: Server) -> dict:
    time.sleep(2)  # let the panes settle after their prompts
    before = server.cpu_seconds()
    started = time.monotonic()
    time.sleep(IDLE_SECONDS)
    elapsed = time.monotonic() - started
    after = server.cpu_seconds()
    return {"panes": IDLE_PANES, "seconds": elapsed, "cpu_percent": (after - before) / elapsed * 100}


def measure_server() -> tuple[dict, dict]:
    scratch = Path(tempfile.mkdtemp(prefix="orbix-bench-publish-"))
    try:
        server = Server(scratch)
        try:
            server.request("workspace.create", {"cwd": str(scratch), "focus": True})
            for index in range(IDLE_PANES - 1):
                server.request("pane.split", {"direction": "right" if index % 2 else "down", "ratio": 0.5, "focus": False})
            panes = server.request("pane.list")["panes"]
            if len(panes) < IDLE_PANES:
                raise SystemExit(f"expected {IDLE_PANES} panes, found {len(panes)}")
            latency = api_latency(server)
            idle = idle_cpu(server)
        finally:
            server.stop()
        return latency, idle
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def hardware() -> dict:
    cpu = "unknown"
    try:
        for line in Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                cpu = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    ram_gb = None
    try:
        for line in Path("/proc/meminfo").read_text().splitlines():
            if line.startswith("MemTotal"):
                ram_gb = round(int(line.split()[1]) / 1024 / 1024, 1)
                break
    except OSError:
        pass
    os_name = ""
    try:
        for line in Path("/etc/os-release").read_text().splitlines():
            if line.startswith("PRETTY_NAME="):
                os_name = line.split("=", 1)[1].strip('"')
    except OSError:
        pass
    kernel = run(["uname", "-sr"], check=False).stdout.strip()
    version = run([str(BINARY), "--version"], check=False).stdout.strip() or "unknown"
    return {
        "cpu": cpu,
        "cores": os.cpu_count() or 0,
        "ram_gb": ram_gb,
        "os": f"{os_name} {kernel}".strip(),
        "version": version,
    }


def fmt(value: float, digits: int = 2) -> str:
    return f"{value:.{digits}f}"


def render_scaling_note(frames: list[dict], lang: str) -> str:
    """How far the median moves across pane counts, read off the numbers themselves."""
    medians = [frame["median_us"] / 1000 for frame in frames]
    spread = max(medians) - min(medians)
    within_noise, beyond_noise = RENDER_NOTES[lang]
    return (within_noise if spread < NOISE_MS else beyond_noise).format(spread=fmt(spread))


def require_linux(platform: str) -> None:
    """Refuse before the slow release build: the measurements need /proc and a unix socket."""
    if platform != "linux":
        raise SystemExit(
            "just bench-publish runs on Linux only (it reads /proc and uses a unix socket); "
            f"this is {platform}. Run it on a Linux machine."
        )


def page(lang: str, context: dict) -> str:
    frames = context["frames"]
    render_note = render_scaling_note(frames, lang)
    latency = context["latency"]
    idle = context["idle"]
    hw = context["hardware"]
    frame_rows = "\n".join(
        f"| {frame['panes']} | {fmt(frame['median_us'] / 1000)} ms | {fmt(frame['p95_us'] / 1000)} ms |"
        for frame in frames
    )
    shared = context.get("shared_note", "")
    if lang == "ja":
        title = "パフォーマンス"
        description = "このマシンで測定した Orbix の描画、API レイテンシ、アイドル CPU。"
        head = f"""---
title: {title}
description: {description}
---

このページの数値は `just bench-publish` がこのマシン上で測定した実測値で、安定版リリースごとに更新されます。同じハードウェアで再測定すれば比較できます。別の環境では絶対値は変わります。

## 測定環境

| 項目 | 値 |
| --- | --- |
| CPU | {hw['cpu']} |
| コア数 | {hw['cores']} |
| メモリ | {hw['ram_gb']} GB |
| OS | {hw['os']} |
| Orbix | {hw['version']} |

{shared}

## 描画スケーリング

1・4・16 ペインで合成フレーム（サーバーのペインサーフェス描画とクライアントの合成）を描くのにかかる時間です。各ペインは 2,000 行の履歴を持ち、40 フレームの中央値と p95 を示します。これは完全再描画の合成値であり、通常の運用でほとんどのフレームを占める増分更新よりも重い測定です。{render_note}

| ペイン数 | 中央値 | p95 |
| --- | --- | --- |
{frame_rows}

## API レイテンシ

Unix ソケット経由で `pane list` を {latency['calls']} 回呼び出したときの往復時間です。CLI と同じく呼び出しごとに新しい接続を開きます。

| 呼び出し数 | p50 | p95 |
| --- | --- | --- |
| {latency['calls']} | {fmt(latency['p50_ms'])} ms | {fmt(latency['p95_ms'])} ms |

## アイドル CPU

アイドル状態のペインを {idle['panes']} 個持つサーバーが {fmt(idle['seconds'], 0)} 秒間に使った CPU 時間（1 コア = 100%）: **{fmt(idle['cpu_percent'])}%**。リクエストはなく、どのペインも出力しません。
"""
    elif lang == "zh-cn":
        title = "性能"
        description = "在这台机器上实测的 Orbix 渲染、API 延迟和空闲 CPU。"
        head = f"""---
title: {title}
description: {description}
---

本页的数字来自 `just bench-publish` 在这台机器上的实测，并在每个稳定版本发布时刷新。在相同硬件上重新测量可以得到可比较的结果;换到其他环境，绝对值会不同。

## 测量环境

| 项目 | 值 |
| --- | --- |
| CPU | {hw['cpu']} |
| 核心数 | {hw['cores']} |
| 内存 | {hw['ram_gb']} GB |
| 操作系统 | {hw['os']} |
| Orbix | {hw['version']} |

{shared}

## 渲染扩展性

绘制一个合成帧（服务器端窗格表面渲染加客户端合成）所需的时间，分别测试 1、4、16 个窗格。每个窗格带有 2,000 行历史，表中是 40 帧的中位数和 p95。这是完全重绘的综合测量，比日常操作中占多数的增量更新更重。{render_note}

| 窗格数 | 中位数 | p95 |
| --- | --- | --- |
{frame_rows}

## API 延迟

通过 Unix 套接字调用 `pane list` {latency['calls']} 次的往返时间。与 CLI 一样，每次调用都打开一个新连接。

| 调用次数 | p50 | p95 |
| --- | --- | --- |
| {latency['calls']} | {fmt(latency['p50_ms'])} ms | {fmt(latency['p95_ms'])} ms |

## 空闲 CPU

一个拥有 {idle['panes']} 个空闲窗格的服务器在 {fmt(idle['seconds'], 0)} 秒内使用的 CPU 份额（1 个核心 = 100%）: **{fmt(idle['cpu_percent'])}%**。期间没有任何请求，窗格也不产生输出。
"""
    else:
        title = "Performance"
        description = "Render scaling, API latency, and idle CPU of Orbix, measured on this machine."
        head = f"""---
title: {title}
description: {description}
---

The numbers on this page come from `just bench-publish`, which measures a release build on the machine it runs on. Each stable release refreshes them. Re-measuring on the same hardware gives comparable results; absolute values differ on other machines.

## Measurement environment

| Item | Value |
| --- | --- |
| CPU | {hw['cpu']} |
| Cores | {hw['cores']} |
| RAM | {hw['ram_gb']} GB |
| OS | {hw['os']} |
| Orbix | {hw['version']} |

{shared}

## Render scaling

The time to draw one synthetic frame, server pane-surface rendering plus client composition, with 1, 4, and 16 panes. Every pane carries 2,000 lines of history; the table shows the median and p95 of 40 frames. This is a full repaint and heavier than the incremental updates that make up most frames in practice. {render_note}

| Panes | Median | p95 |
| --- | --- | --- |
{frame_rows}

## API latency

Round-trip time of {latency['calls']} `pane list` calls over the unix socket, each on a fresh connection the way the CLI does it.

| Calls | p50 | p95 |
| --- | --- | --- |
| {latency['calls']} | {fmt(latency['p50_ms'])} ms | {fmt(latency['p95_ms'])} ms |

## Idle CPU

The share of one core (100% = one core) a server with {idle['panes']} idle panes used over {fmt(idle['seconds'], 0)} seconds with no requests and no pane output: **{fmt(idle['cpu_percent'])}%**.
"""
    return head


SHARED_NOTES = {
    "": "The measurements ran on a shared virtual machine with four cores that other builds were using at the same time, so they are a noisy lower bound rather than a best case.",
    "ja": "測定は他のビルドと同時に共有されていた 4 コアの仮想マシンで行われたため、最良値ではなくノイズを含む下限です。",
    "zh-cn": "测量在一台与其他构建同时共享的四核虚拟机上进行，因此这些数字是含噪声的下限，而非最佳情况。",
}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--skip-build", action="store_true", help="reuse the existing release build")
    parser.add_argument("--shared-vm", action="store_true", help="note that the machine was shared with other workloads")
    parser.add_argument("--dry-run", action="store_true", help="print the measurements without writing the page")
    args = parser.parse_args(argv)
    require_linux(sys.platform)

    if not args.skip_build or not BINARY.exists():
        build_release()
    frames = render_scaling()
    latency, idle = measure_server()
    hw = hardware()
    context = {
        "frames": frames,
        "latency": latency,
        "idle": idle,
        "hardware": hw,
    }
    print(json.dumps(context, indent=2))
    if args.dry_run:
        return 0
    for lang in ("", "ja", "zh-cn"):
        context["shared_note"] = SHARED_NOTES[lang] if args.shared_vm else ""
        target = DOCS / lang / "performance.mdx" if lang else DOCS / "performance.mdx"
        target.write_text(page(lang, context), encoding="utf-8")
        print(f"wrote {target.relative_to(ROOT)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
