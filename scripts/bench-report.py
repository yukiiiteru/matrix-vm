#!/usr/bin/env python3
"""Run the Matrix-VM launch matrix and render an offline benchmark report."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from datetime import datetime
from functools import partial
import hashlib
from html import escape
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from itertools import product
import json
import math
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid


NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")
MODES = {
    "baseline": "Dynamic loading",
    "cold": "Cold boot + EROFS",
    "restore": "Snapshot restore + hotplug",
}
MEASUREMENT_ERRORS = (OSError, RuntimeError)


def name(value):
    if not NAME.fullmatch(value):
        raise argparse.ArgumentTypeError(f"invalid Matrix-VM name: {value!r}")
    return value


def names(value):
    result = [name(item.strip()) for item in value.split(",")]
    if len(set(result)) != len(result):
        raise argparse.ArgumentTypeError("names must be unique within each list")
    return result


def assignment(value):
    key, sep, path = value.partition("=")
    if not sep or not path:
        raise argparse.ArgumentTypeError("expected NAME=PATH")
    return name(key), Path(path)


def parse_args(argv=None):
    release = Path("./target/release/matrixvm")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--matrixvm", default=f"./{release}" if release.is_file() else "matrixvm",
                        help="Matrix-VM client binary")
    parser.add_argument("--socket", default=os.environ.get(
        "MATRIXVM_SOCKET", "/run/matrix-vm/matrixvmd.sock"))
    parser.add_argument("--data-dir", type=Path, default=Path("./data"),
                        help="daemon data directory, for resolving local artifact paths")
    parser.add_argument("--tasks", type=names, help="comma-separated task names")
    parser.add_argument("--agents", type=names, help="comma-separated agent names")
    parser.add_argument("--snapshot", type=name, help="template snapshot for restore")
    parser.add_argument("--create-snapshot", action="store_true",
                        help="create the named snapshot from a new diskless template")
    parser.add_argument("--concurrency", type=int, default=2)
    parser.add_argument("--vcpus", type=int, default=2)
    parser.add_argument("--mem-mib", type=int, default=1024)
    parser.add_argument("--cmd", default="true", help="shell command to verify each sandbox")
    parser.add_argument("--host-bind", default="172.26.0.1",
                        help="guest-reachable host IP for archive transfers")
    parser.add_argument("--agent-tarball", type=assignment, action="append", default=[],
                        metavar="NAME=PATH")
    parser.add_argument("--agent-dir", type=assignment, action="append", default=[],
                        metavar="NAME=PATH")
    parser.add_argument("--empty-agent", type=name, default="empty-agent")
    parser.add_argument("--output-dir", type=Path,
                        help="destination (default: bench-results/YYYYMMDD-HHMMSS)")
    parser.add_argument("--title", default="Matrix-VM Benchmark Report")
    for mode in (*MODES, "build"):
        parser.add_argument(f"--skip-{mode}", action="store_true")
    parser.add_argument("--render-only", type=Path, metavar="REPORT_JSON",
                        help="render an existing report in its directory by default")
    args = parser.parse_args(argv)
    if args.concurrency < 1 or not 1 <= args.vcpus <= 255 or not 1 <= args.mem_mib < 2**44:
        parser.error("require concurrency >= 1, 1 <= vcpus <= 255, and 1 <= mem-mib < 2^44")
    if not args.render_only:
        if not args.tasks or not args.agents:
            parser.error("--tasks and --agents are required")
        if not args.snapshot and (not args.skip_restore or args.create_snapshot):
            parser.error("--snapshot is required for restore or --create-snapshot")
    elif args.create_snapshot:
        parser.error("--create-snapshot cannot be used with --render-only")
    if args.output_dir is None:
        args.output_dir = (args.render_only.parent if args.render_only else
                           Path("bench-results") / datetime.now().strftime("%Y%m%d-%H%M%S"))
    args.agent_tarball = dict(args.agent_tarball)
    args.agent_dir = dict(args.agent_dir)
    return args


def elapsed_ms(start):
    return (time.perf_counter() - start) * 1000


def percentile(ordered, fraction):
    if not ordered:
        return None
    rank = (len(ordered) - 1) * fraction
    lower, upper = math.floor(rank), math.ceil(rank)
    return ordered[lower] + (ordered[upper] - ordered[lower]) * (rank - lower)


def statistics(values):
    ordered = sorted(value for value in values if value is not None)
    if not ordered:
        return None
    return dict(count=len(ordered), mean=sum(ordered) / len(ordered), p50=percentile(ordered, .5),
                p95=percentile(ordered, .95), min=ordered[0], max=ordered[-1])


class MatrixError(RuntimeError):
    def __init__(self, message, stderr):
        super().__init__(message)
        status = re.search(r"HTTP (\d{3}):", stderr)
        self.status = int(status[1]) if status else None


class Matrix:
    def __init__(self, args):
        self.args = args
        self.prefix = f"dyn-{uuid.uuid4().hex[:16]}-"
        self.resources = ("--vcpus", str(args.vcpus), "--mem-mib", str(args.mem_mib))
        self.interrupted = False

    def call(self, *args, accept_json_failure=False):
        command = [self.args.matrixvm, "--socket", self.args.socket, "--json", *args]
        # Let an in-flight client return ownership information before cleanup on Ctrl-C.
        with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True, errors="replace", start_new_session=True) as proc:
            while True:
                try:
                    stdout, stderr = proc.communicate()
                    break
                except KeyboardInterrupt:
                    self.interrupted = True
            if proc.returncode and not (accept_json_failure and stdout.strip()):
                detail = stderr.strip() or f"exit status {proc.returncode}"
                raise MatrixError(f"matrixvm {args[0]}: {detail}", stderr)
            try:
                return json.loads(stdout)
            except ValueError as error:
                raise MatrixError(f"matrixvm {args[0]} returned invalid JSON", stderr) from error

    def check_interrupt(self):
        if self.interrupted:
            raise KeyboardInterrupt

    def remove(self, vm_id):
        try:
            self.call("remove", "--force", vm_id)
        except MatrixError as error:
            if error.status != 404:
                raise

    @contextmanager
    def launch(self, suffix, task=None, agent=None, snapshot=None):
        vm_id = self.prefix + suffix
        if snapshot:
            command = ("restore", "--snapshot", snapshot, "--task", task, "--agent", agent)
        elif task is None:
            command = ("boot", "--template", *self.resources)
        else:
            command = ("boot", "--task", task, "--agent", agent, *self.resources)
        owned = True
        try:
            try:
                operation = self.call(*command, "--name", vm_id)
            except MatrixError as error:
                owned = error.status != 409
                raise
            if operation["vm"]["state"] != "Running":
                raise RuntimeError(f"{vm_id} did not reach Running")
            self.check_interrupt()
            yield vm_id, operation
        finally:
            if owned:
                self.remove(vm_id)

    def exec(self, vm_id, script, *flags):
        return self.call("exec", vm_id, *flags, "--", "/bin/sh", "-lc", script,
                         accept_json_failure=True)


def error_message(result):
    if result["timed_out"]:
        return "guest command timed out"
    return f"guest command exited {result['exit_code']}: {result['stderr'].strip()}"


def native_bench(matrix, args, mode, warnings):
    before = {vm["id"] for vm in matrix.call("list")}
    command = ["bench", "--mode", mode, "--tasks", ",".join(args.tasks), "--agents",
               ",".join(args.agents), "--concurrency", str(args.concurrency),
               *matrix.resources, f"--cmd={args.cmd}"]
    if mode == "restore":
        command += ["--snapshot", args.snapshot]
    report = matrix.call(*command, accept_json_failure=True)
    batch, = report["batches"]
    try:
        after = {vm["id"] for vm in matrix.call("list")}
    except MEASUREMENT_ERRORS as error:
        warnings.append(f"Could not list VMs after {mode}: {error}")
        after = {row["vm_id"] for row in batch["instances"]}
    for row in batch["instances"]:
        vm_id = row["vm_id"]
        conflict = any(error.startswith("launch failed:") and "HTTP 409:" in error
                       for error in row["errors"])
        if vm_id in after - before and re.fullmatch(r"bench-[0-9a-f]+", vm_id) and not conflict:
            try:
                matrix.remove(vm_id)
            except MEASUREMENT_ERRORS as error:
                warnings.append(f"Cleanup of {vm_id}: {error}")
    matrix.check_interrupt()
    return batch


def copy_exact(source, target, length):
    while length:
        block = source.read(min(length, 1024 * 1024))
        if not block:
            raise ValueError("incomplete HTTP body")
        target.write(block)
        length -= len(block)


class ArchiveHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        archive = self.server.archives.get(self.path)
        try:
            if archive is None:
                raise FileNotFoundError
            stream = archive.open("rb")
        except OSError:
            self.send_error(404)
            return
        with stream:
            self.send_response(200)
            self.send_header("Content-Type", "application/gzip")
            self.send_header("Content-Length", str(os.fstat(stream.fileno()).st_size))
            self.end_headers()
            try:
                shutil.copyfileobj(stream, self.wfile)
            except OSError:
                pass

    def read_upload(self, target):
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            while True:
                header = self.rfile.readline(8192)
                if not re.fullmatch(rb"[0-9a-fA-F]+(?:;[^\r\n]*)?\r\n", header):
                    raise ValueError("invalid chunk header")
                length = int(header.split(b";", 1)[0], 16)
                if length == 0:
                    if self.rfile.readline(8192) != b"\r\n":
                        raise ValueError("unexpected chunk trailer")
                    return
                copy_exact(self.rfile, target, length)
                if self.rfile.read(2) != b"\r\n":
                    raise ValueError("invalid chunk ending")
        else:
            length = int(self.headers["Content-Length"])
            if length <= 0:
                raise ValueError("invalid content length")
            copy_exact(self.rfile, target, length)

    def do_PUT(self):
        upload = self.server.upload
        if upload is None or self.path != upload[0] or self.headers.get("X-Upload-Key") != upload[2]:
            self.send_error(404)
            return
        destination = upload[1]
        self.connection.settimeout(60)
        try:
            with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as target:
                staged = Path(target.name)
                try:
                    self.read_upload(target)
                    target.close()
                    staged.replace(destination)
                finally:
                    staged.unlink(missing_ok=True)
        except (OSError, ValueError, TypeError):
            self.send_error(400, "Incomplete upload")
            return
        self.send_response(201)
        self.end_headers()


@contextmanager
def archive_server(host):
    with ThreadingHTTPServer((host, 0), ArchiveHandler) as server:
        server.archives = {}
        server.upload = None
        server.url = f"http://{host}:{server.server_port}"
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()


# POSIX sh has no portable pipefail. Capture the producer status in the sandbox.
GUEST_PIPE = r"""
set -eu
status_dir=$(mktemp -d)
trap 'rm -rf "$status_dir"' EXIT
checked_pipe() {
    ( set +e; "$1"; printf '%s\n' "$?" > "$status_dir/producer" ) | "$2"
    test "$(cat "$status_dir/producer")" = 0
}
unset http_proxy HTTP_PROXY https_proxy HTTPS_PROXY all_proxy ALL_PROXY
"""


def upload_script(server, endpoint, key):
    python_upload = """import http.client, sys
from urllib.parse import urlsplit
url = urlsplit(sys.argv[1])
conn = http.client.HTTPConnection(url.hostname, url.port, timeout=60)
conn.request('PUT', url.path, body=sys.stdin.buffer,
             headers={'X-Upload-Key': sys.argv[2]}, encode_chunked=True)
response = conn.getresponse()
sys.exit(0 if response.status == 201 else 1)
"""
    return GUEST_PIPE + f"""
url={shlex.quote(server.url + endpoint)}
key={shlex.quote(key)}
pack() {{ tar -czf - -C /opt/agent .; }}
upload() {{
    if command -v curl >/dev/null 2>&1; then
        curl -fsS -H "X-Upload-Key: $key" --upload-file - "$url"
    else
        python3 -c {shlex.quote(python_upload)} "$url" "$key"
    fi
}}
checked_pipe pack upload
"""


def load_script(url):
    python_download = ("import shutil, sys, urllib.request; "
                       "shutil.copyfileobj(urllib.request.urlopen(sys.argv[1]), sys.stdout.buffer)")
    python_unpack = (
        "import sys, tarfile; "
        "tarfile.open(fileobj=sys.stdin.buffer, mode='r|gz').extractall('/opt/agent-dyn')"
    )
    return GUEST_PIPE + fr"""
url={shlex.quote(url)}
mkdir -p /opt/agent-dyn
download() {{
    if command -v curl >/dev/null 2>&1; then
        curl -fsS "$url"
    elif command -v python3 >/dev/null 2>&1; then
        python3 -c {shlex.quote(python_download)} "$url"
    else
        wget -qO- "$url"
    fi
}}
unpack() {{
    if command -v python3 >/dev/null 2>&1; then
        python3 -c {shlex.quote(python_unpack)}
    else
        tar -xzf - -C /opt/agent-dyn
    fi
}}
checked_pipe download unpack
chmod -R a-w /opt/agent-dyn
if size=$(du -sb /opt/agent-dyn 2>/dev/null); then
    printf '%s\n' "${{size%%[[:space:]]*}}"
else
    size=$(du -sk /opt/agent-dyn)
    printf '%s\n' "$(( ${{size%%[[:space:]]*}} * 1024 ))"
fi
"""


def local_artifact(path, data_dir):
    path = Path(path)
    if path.is_absolute():
        return path
    try:
        path.stat()
    except OSError:
        return data_dir / path
    return path


def readable_size(path):
    try:
        with path.open("rb") as stream:
            return os.fstat(stream.fileno()).st_size
    except OSError:
        return None


def run_tool(*command):
    result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            text=True, errors="replace")
    if result.returncode:
        raise RuntimeError(f"{command[0]}: {result.stdout.strip() or result.returncode}")


def pack_directory(source, destination):
    started = time.perf_counter()
    run_tool("tar", "-czf", destination, "-C", source, ".")
    return elapsed_ms(started)


def guest_archive(matrix, server, name, destination, index, snapshot, warnings):
    endpoint = f"/upload/{name}.tar.gz"
    key = uuid.uuid4().hex
    server.upload = (endpoint, destination, key)
    try:
        if snapshot:
            try:
                with matrix.launch(f"pack-{index}-restore", matrix.args.tasks[0], name,
                                   snapshot) as (vm_id, _):
                    result = matrix.exec(vm_id, upload_script(server, endpoint, key),
                                         "--timeout-secs", "3600")
                    if result["exit_code"] or result["timed_out"]:
                        raise RuntimeError(error_message(result))
                return result["duration_ms"]
            except MEASUREMENT_ERRORS as error:
                warnings.append(f"{name} archive helper restore: {error}")
        with matrix.launch(f"pack-{index}", matrix.args.tasks[0], name) as (vm_id, _):
            result = matrix.exec(vm_id, upload_script(server, endpoint, key),
                                 "--timeout-secs", "3600")
            if result["exit_code"] or result["timed_out"]:
                raise RuntimeError(error_message(result))
        return result["duration_ms"]
    finally:
        server.upload = None


def prepare_archive(matrix, agent, index, manifest, work, get_server, warnings):
    args = matrix.args
    destination = work / f"{agent}.tar.gz"
    info = dict(source=None, tarball_bytes=None, pack_ms=None, guest_upload_ms=None)
    if agent in args.agent_tarball:
        shutil.copyfile(args.agent_tarball[agent], destination)
        info["source"] = "provided tarball"
    elif agent in args.agent_dir:
        info.update(source="provided directory",
                    pack_ms=pack_directory(args.agent_dir[agent], destination))
    else:
        fsck = shutil.which("fsck.erofs")
        path = local_artifact(manifest["path"], args.data_dir) if manifest else None
        if fsck and path and readable_size(path) is not None:
            try:
                with tempfile.TemporaryDirectory(dir=work) as extract:
                    source = Path(extract) / "agent"
                    run_tool(fsck, f"--extract={source}", path)
                    info.update(source="local EROFS", pack_ms=pack_directory(source, destination))
            except MEASUREMENT_ERRORS as error:
                warnings.append(f"{agent} local extraction: {error}")
        if info["source"] is None:
            destination.unlink(missing_ok=True)
            info.update(source="guest EROFS",
                        guest_upload_ms=guest_archive(matrix, get_server(), agent, destination, index,
                                                      args.snapshot, warnings))
    info["tarball_bytes"] = destination.stat().st_size
    return destination, info


def dynamic_instance(matrix, server, item):
    index, (task, agent) = item
    row = dict(vm_id=matrix.prefix + str(index), task=task, agent=agent, ok=False,
               cold_boot_ms=None, load_agent_ms=None, total_ready_ms=None, verify_ms=None,
               duplicated_bytes=None, timings=[], errors=[], warnings=[])
    endpoint = f"/{agent}.tar.gz"
    if endpoint not in server.archives:
        row["errors"].append("agent archive unavailable")
        return row
    started = time.perf_counter()
    try:
        with matrix.launch(str(index), task, matrix.args.empty_agent) as (vm_id, operation):
            row["cold_boot_ms"] = elapsed_ms(started)
            row["timings"].append(operation["timing"])
            row["warnings"].extend(operation.get("warnings", []))
            started = time.perf_counter()
            result = matrix.exec(vm_id, load_script(server.url + endpoint), "--timeout-secs", "3600")
            row["load_agent_ms"] = elapsed_ms(started)
            row["timings"].append(result["timing"])
            if result["exit_code"] or result["timed_out"]:
                raise RuntimeError(error_message(result))
            size = result["stdout"].strip().splitlines()
            if not size or not re.fullmatch(r"[0-9]+", size[-1]):
                raise RuntimeError("guest did not return an agent size")
            row["duplicated_bytes"] = int(size[-1])
            row["total_ready_ms"] = row["cold_boot_ms"] + row["load_agent_ms"]
            verify = """
if command -v mount >/dev/null 2>&1; then
    mount --bind /opt/agent-dyn /opt/agent 2>/dev/null &&
        mount -o remount,bind,ro /opt/agent 2>/dev/null || :
fi
export PATH="/opt/agent-dyn/bin:$PATH"
if [ -f /opt/agent-dyn/etc/ssl/ca-certificates.crt ]; then
    export SSL_CERT_FILE=/opt/agent-dyn/etc/ssl/ca-certificates.crt
fi
""" + matrix.args.cmd
            started = time.perf_counter()
            result = matrix.exec(vm_id, verify)
            row["verify_ms"] = elapsed_ms(started)
            row["timings"].append(result["timing"])
            if result["exit_code"] or result["timed_out"]:
                raise RuntimeError(error_message(result))
        row["ok"] = True
    except MEASUREMENT_ERRORS as error:
        row["errors"].append(str(error))
    return row


def dynamic_bench(matrix, server, args):
    started = time.perf_counter()
    items = enumerate(product(args.tasks, args.agents))
    with ThreadPoolExecutor(max_workers=min(args.concurrency, len(args.tasks) * len(args.agents))) as pool:
        rows = list(pool.map(partial(dynamic_instance, matrix, server), items))
    batch_ms = elapsed_ms(started)
    succeeded = sum(row["ok"] for row in rows)
    metrics = {key: statistics(row[key] for row in rows)
               for key in ("total_ready_ms", "cold_boot_ms", "load_agent_ms")}
    sizes = statistics(row["duplicated_bytes"] for row in rows)
    return dict(mode="baseline", **metrics, launch_latency=metrics["total_ready_ms"],
                batch_ms=batch_ms, instances_per_sec=succeeded * 1000 / batch_ms if batch_ms else 0,
                succeeded=succeeded, failed=len(rows) - succeeded,
                duplicated_bytes=sizes["mean"] if sizes else None, instances=rows)


def build_erofs(mkfs, archive, work):
    with tempfile.TemporaryDirectory(dir=work) as tmp:
        source = Path(tmp) / "source"
        source.mkdir()
        image = Path(tmp) / "agent.erofs"
        run_tool("tar", "-xzf", archive, "-C", source, "--no-same-owner")
        started = time.perf_counter()
        run_tool(mkfs, image, source)
        digest = hashlib.sha256()
        with image.open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(block)
        return dict(build_ms=elapsed_ms(started), build_sha256=digest.hexdigest(),
                    built_erofs_bytes=image.stat().st_size)


def complete_sum(values):
    values = list(values)
    return None if None in values else sum(values)


def storage_measurements(images, args):
    manifests = {item["name"]: item for item in images["tasks"]}
    layers, task_rows = {}, {}
    for task in args.tasks:
        manifest = manifests.get(task)
        if manifest is None:
            task_rows[task] = None
            continue
        task_rows[task] = []
        for layer in manifest["layers"]:
            digest = layer["sha256"]
            if digest not in layers:
                layers[digest] = dict(bytes=None, tasks=[])
            entry = layers[digest]
            if entry["bytes"] is None:
                entry["bytes"] = readable_size(local_artifact(layer["path"], args.data_dir))
            if task not in entry["tasks"]:
                entry["tasks"].append(task)
            task_rows[task].append(digest)
    unique = complete_sum(entry["bytes"] for entry in layers.values())
    naive = complete_sum(
        None if digests is None else complete_sum(layers[d]["bytes"] for d in digests)
        for digests in task_rows.values())
    if None in task_rows.values():
        unique = None
    agents = {item["name"]: item for item in images["agents"]}
    return dict(task_layers=layers, tasks=task_rows, unique_task_bytes=unique, naive_task_bytes=naive,
                task_dedup_saved_bytes=naive - unique if None not in (naive, unique) else None,
                agent_erofs_bytes={
                    name: readable_size(local_artifact(agents[name]["path"], args.data_dir))
                    if name in agents else None for name in args.agents})


def scale_projection(storage, archives, duplicated_bytes, tasks=1000, agents=10):
    sample_tasks = len(storage["tasks"])
    sample_agents = len(storage["agent_erofs_bytes"])
    combinations = tasks * agents

    def scale(total, count, target):
        return round(total * target / count) if total is not None and count else None

    shared = complete_sum(layer["bytes"] for layer in storage["task_layers"].values()
                          if len(layer["tasks"]) > 1)
    unique = storage["unique_task_bytes"]
    per_task = scale(unique - shared if None not in (unique, shared) else None, sample_tasks, tasks)
    task_store = complete_sum((shared, per_task))
    naive_tasks = scale(storage["naive_task_bytes"], sample_tasks, combinations)
    agent_bytes = complete_sum(storage["agent_erofs_bytes"].values())
    agent_store = scale(agent_bytes, sample_agents, agents)
    prebaked_agents = scale(agent_bytes, sample_agents, combinations)
    archive_bytes = complete_sum(archives.get(agent, {}).get("tarball_bytes")
                                 for agent in storage["agent_erofs_bytes"])
    archive_store = scale(archive_bytes, sample_agents, agents)
    guest_copies = scale(duplicated_bytes, 1, combinations)

    def row(label, task_bytes, agent_bytes, guest_bytes):
        persistent = complete_sum((task_bytes, agent_bytes))
        return dict(layout=label, task_bytes=task_bytes, agent_bytes=agent_bytes,
                    persistent_bytes=persistent, guest_duplicate_bytes=guest_bytes,
                    total_bytes=complete_sum((persistent, guest_bytes)))

    return dict(tasks=tasks, agents=agents, combinations=combinations, rows=[
        row("Matrix-VM shared EROFS", task_store, agent_store, 0),
        row("Pre-baked task × agent", naive_tasks, prebaked_agents, 0),
        row("Dynamic loading", task_store, archive_store, guest_copies),
    ], assumptions=[
        "Task layers shared by multiple sampled tasks are stored once. Remaining unique bytes "
        "scale with task count. Agent sizes scale from the requested agent sample.",
        "Pre-baked storage uses the sum of measured task and agent layer sizes as a proxy for "
        "each combined image.",
        f"Dynamic guest duplication scales the measured per-VM average to {combinations:,} live VM copies. "
        "Totals exclude the template snapshot, empty agent placeholder, and base writable disks.",
        "Unavailable input sizes propagate to dependent totals.",
    ])


def host_metadata():
    try:
        pages, size = os.sysconf("SC_PHYS_PAGES"), os.sysconf("SC_PAGE_SIZE")
        ram = pages * size if pages > 0 and size > 0 else None
    except (OSError, ValueError):
        ram = None
    return dict(hostname=platform.node(), architecture=platform.machine(), cpu_cores=os.cpu_count(),
                ram_bytes=ram, kernel=f"{platform.system()} {platform.release()}")


def run_benchmark(args):
    matrix = Matrix(args)
    images = matrix.call("image", "list")
    modes, archives, warnings = {}, {}, []
    config = {key: getattr(args, key) for key in
              ("tasks", "agents", "snapshot", "vcpus", "mem_mib", "concurrency", "cmd",
               "matrixvm", "socket", "host_bind", "empty_agent", "create_snapshot",
               "skip_baseline", "skip_cold", "skip_restore", "skip_build")}
    config.update(data_dir=str(args.data_dir),
                  agent_tarball={name: str(path) for name, path in args.agent_tarball.items()},
                  agent_dir={name: str(path) for name, path in args.agent_dir.items()})
    report = dict(schema_version=1, title=args.title, timestamp=datetime.now().astimezone().isoformat(),
                  host=host_metadata(), config=config, modes=modes, archives=archives,
                  run_id=matrix.prefix.removeprefix("dyn-").rstrip("-"),
                  warnings=warnings, events=[], storage=storage_measurements(images, args))
    registered_agents = {item["name"]: item for item in images["agents"]}

    if args.create_snapshot:
        with matrix.launch("template") as (vm_id, _):
            matrix.call("snapshot", vm_id, "--name", args.snapshot)
            report["events"].append(f"Created template snapshot {args.snapshot}")
            matrix.call("shutdown", vm_id)
        matrix.check_interrupt()

    mkfs = shutil.which("mkfs.erofs") if not args.skip_build else None
    if not args.skip_build and not mkfs:
        warnings.append("mkfs.erofs is unavailable. EROFS build times are missing.")

    if not args.skip_baseline or not args.skip_build:
        try:
            with ExitStack() as stack:
                work = Path(stack.enter_context(tempfile.TemporaryDirectory()))
                server = None

                def get_server():
                    nonlocal server
                    if server is None:
                        server = stack.enter_context(archive_server(args.host_bind))
                    return server

                paths = {}
                for index, agent in enumerate(args.agents):
                    try:
                        archive, info = prepare_archive(matrix, agent, index, registered_agents.get(agent),
                                                        work, get_server, warnings)
                        archives[agent] = info
                        paths[f"/{agent}.tar.gz"] = archive
                        if mkfs:
                            info.update(build_erofs(mkfs, archive, work))
                    except MEASUREMENT_ERRORS as error:
                        warnings.append(f"{agent}: {error}")
                    matrix.check_interrupt()
                if not args.skip_baseline:
                    server = get_server()
                    server.archives = paths
                    if paths and args.empty_agent not in registered_agents:
                        with tempfile.TemporaryDirectory() as empty:
                            try:
                                matrix.call("image", "create-agent", args.empty_agent, "--from-dir", empty)
                            except MatrixError as error:
                                if error.status != 409:
                                    raise
                    matrix.check_interrupt()
                    modes["baseline"] = dynamic_bench(matrix, server, args)
        except MEASUREMENT_ERRORS as error:
            warnings.append(f"Archive preparation or dynamic benchmark: {error}")
    for mode in ("cold", "restore"):
        if not getattr(args, f"skip_{mode}"):
            try:
                matrix.check_interrupt()
                modes[mode] = native_bench(matrix, args, mode, warnings)
            except MEASUREMENT_ERRORS as error:
                warnings.append(f"{MODES[mode]}: {error}")
    matrix.check_interrupt()
    report["projection"] = scale_projection(report["storage"], archives,
                                            modes.get("baseline", {}).get("duplicated_bytes"))
    report["change_cost"] = [
        dict(change="One harness", matrix_vm="1 agent EROFS, 0 task or template rebuilds",
             pre_baked=len(args.tasks), dynamic="1 tarball repack, then load on each launch"),
        dict(change="One task", matrix_vm="1 task layer EROFS, 0 agent or template rebuilds",
             pre_baked=len(args.agents), dynamic="1 task layer EROFS"),
    ]
    return report


def html(value):
    return escape(str(value), quote=True)


def number(value, places=2):
    return "—" if value is None else f"{value:,.{places}f}"


def byte_size(value):
    if value is None:
        return "—"
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if value < 1024 or unit == "TiB":
            return f"{number(value, 0 if unit == 'B' else 2)} {unit}"
        value /= 1024


def table(headers, rows, empty="No measurements available."):
    headers_html = "".join(f'<th scope="col">{html(header)}</th>' for header in headers)
    rows_html = "".join("<tr>" + "".join(f"<td>{cell}</td>" for cell in row) + "</tr>"
                        for row in rows)
    if not rows_html:
        rows_html = f'<tr><td colspan="{len(headers)}" class="muted">{html(empty)}</td></tr>'
    return f'<div class="table-wrap"><table><thead><tr>{headers_html}</tr></thead><tbody>{rows_html}</tbody></table></div>'


def launch_metric(modes, mode, metric):
    return (modes.get(mode, {}).get("launch_latency") or {}).get(metric)


def baseline_segments(batch, metric, total):
    ready = sorted((row for row in batch.get("instances", []) if row.get("total_ready_ms") is not None),
                   key=lambda row: row["total_ready_ms"])
    boots = [row.get("cold_boot_ms") for row in ready]
    if not boots or None in boots:
        cold = (batch.get("cold_boot_ms") or {}).get(metric)
        if cold is None:
            return [(total, "boot")]
    elif metric == "mean":
        cold = sum(boots) / len(boots)
    else:
        cold = percentile(boots, {"p50": .5, "p95": .95}[metric])
    cold = min(total, cold)
    return [(cold, "boot"), (total - cold, "load")]


def launch_chart(modes):
    labels = {"mean": "Mean", "p50": "p50", "p95": "p95"}
    limit = max((launch_metric(modes, mode, metric) or 0
                 for mode, metric in product(MODES, labels)), default=0)
    groups = []
    for metric, label in labels.items():
        bars = []
        for mode, title in MODES.items():
            value = launch_metric(modes, mode, metric)
            graphic = ""
            if value is not None:
                segments = (baseline_segments(modes[mode], metric, value) if mode == "baseline"
                            else [(value, mode)])
                x = 0
                for ms, color in segments:
                    width = 500 * ms / (limit or 1)
                    graphic += (f'<rect class="{color}" x="{x:.3f}" y="0" '
                                f'width="{width:.3f}" height="16"></rect>')
                    x += width
            bars.append(
                f'<div class="bar-row"><span>{title}</span>'
                f'<svg width="500" height="16" viewBox="0 0 500 16" aria-hidden="true" '
                f'preserveAspectRatio="none">{graphic}</svg>'
                f'<span class="value">{number(value)}{" ms" if value is not None else ""}</span></div>')
        groups.append(f'<div class="chart-group"><h3>{label}</h3>{"".join(bars)}</div>')
    return "".join(groups)


def summary_cards(report):
    modes = report.get("modes", {})
    restore = launch_metric(modes, "restore", "mean")

    def speedup(mode):
        other = launch_metric(modes, mode, "mean")
        return f"{number(other / restore)}×" if other is not None and restore else "—"

    storage = report.get("storage", {})
    saved, naive = storage.get("task_dedup_saved_bytes"), storage.get("naive_task_bytes")
    dedup = f"{number(100 * saved / naive, 1)}% of sampled task bytes" if saved is not None and naive else ""
    throughput = modes.get("restore", {}).get("instances_per_sec")
    return "".join(
        f'<article class="kpi"><h2>{label}</h2><strong>{value}</strong><p>{detail}</p></article>'
        for label, value, detail in [
            ("Restore mean launch", f"{number(restore)} ms" if restore is not None else "—",
             f'{speedup("baseline")} vs. dynamic · {speedup("cold")} vs. cold'),
            ("Restore throughput", f"{number(throughput)} /s" if throughput is not None else "—",
             "Successful instances per second"),
            ("Per-VM agent duplication eliminated",
             byte_size(modes.get("baseline", {}).get("duplicated_bytes")),
             "Average writable copy avoided with shared EROFS"),
            ("Task layer dedup savings", byte_size(saved), dedup),
        ])


def span_table(modes):
    spans = {}
    for mode in ("cold", "restore"):
        for span in modes.get(mode, {}).get("spans", []):
            spans.setdefault((span["clock"], span["span"]), {})[mode] = span
    return table(("Clock", "Span", "Cold mean (ms)", "Cold p95 (ms)",
                  "Restore mean (ms)", "Restore p95 (ms)"),
                 ((html("Guest monotonic" if clock == "guest_monotonic" else "Host"), html(label),
                   *(number(values.get(mode, {}).get(metric))
                     for mode, metric in product(("cold", "restore"), ("mean", "p95"))))
                  for (clock, label), values in sorted(spans.items(), reverse=True)))


def instance_table(config, modes):
    instances = {mode: {(row["task"], row["agent"]): row for row in batch.get("instances", [])}
                 for mode, batch in modes.items()}
    pairs = list(product(config.get("tasks", []), config.get("agents", [])))
    if not pairs:
        pairs = list(dict.fromkeys(pair for rows in instances.values() for pair in rows))

    def mode_cell(mode, pair):
        row = instances.get(mode, {}).get(pair)
        if row is None:
            return "—"
        success = row.get("ok", row.get("status") == "succeeded")
        badge = '<span class="pass">Pass</span>' if success else '<span class="fail">Fail</span>'
        launch = row.get("total_ready_ms") if mode == "baseline" else row.get("launch_ms")
        details = [f"{number(launch)} ms ready"] if launch is not None else []
        timing_fields = (("cold_boot_ms", "boot"), ("load_agent_ms", "load"), ("verify_ms", "verify")) if mode == "baseline" else (
            ("exec_ms", "verify"), ("shutdown_ms", "shutdown"))
        breakdown = [f"{number(row[key])} ms {label}" for key, label in timing_fields
                     if row.get(key) is not None]
        if breakdown:
            details.append(" · ".join(breakdown))
        diagnostics = row.get("errors", []) + row.get("warnings", [])
        notes = ("<details><summary>Details</summary><ul>" +
                 "".join(f"<li>{html(item)}</li>" for item in diagnostics) + "</ul></details>"
                 if diagnostics else "")
        return badge + "".join(f'<span class="instance-detail">{html(detail)}</span>'
                               for detail in details) + notes

    return table(("Task", "Agent", *MODES.values()),
                 ((html(task), html(agent), *(mode_cell(mode, (task, agent)) for mode in MODES))
                  for task, agent in pairs))


def render_html(report, template_path=None):
    config, host = report.get("config", {}), report.get("host", {})
    modes, archives = report.get("modes", {}), report.get("archives", {})
    projection = report.get("projection", {})
    storage = report.get("storage", {})
    title = html(report.get("title", "Matrix-VM Benchmark Report"))
    pills = [
        f'{len(config.get("tasks", []))} T × {len(config.get("agents", []))} A',
        f'Concurrency {config.get("concurrency", "—")}',
        f'{config.get("vcpus", "—")} vCPUs cold',
        f'{config.get("mem_mib", "—")} MiB cold',
        f'Snapshot {config.get("snapshot") or "—"}',
    ]
    restore_sizes = sorted({(row["vcpus"], row["mem_mib"])
                            for row in modes.get("restore", {}).get("instances", [])
                            if row.get("vcpus") is not None and row.get("mem_mib") is not None})
    pills.extend(f"Restore {cpus} vCPUs / {mem} MiB" for cpus, mem in restore_sizes)
    meta = [report.get("timestamp"), host.get("hostname"), host.get("architecture"),
            f'{host["cpu_cores"]} logical cores' if host.get("cpu_cores") is not None else None,
            f'{byte_size(host["ram_bytes"])} RAM' if host.get("ram_bytes") is not None else None,
            host.get("kernel")]
    build_rows = [
        (html(agent), html(info.get("source") or "—"), byte_size(info.get("tarball_bytes")),
         byte_size(storage.get("agent_erofs_bytes", {}).get(agent)), number(info.get("pack_ms")),
         number(info.get("guest_upload_ms")), number(info.get("build_ms")))
        for agent in config.get("agents", list(archives))
        for info in [archives.get(agent, {})]
    ]
    summary_rows = [
        (label, number(batch.get("batch_ms", batch.get("total_batch_ms"))),
         number(batch.get("instances_per_sec")), number(batch.get("succeeded"), 0),
         number(batch.get("failed"), 0))
        for mode, label in MODES.items() if (batch := modes.get(mode)) is not None
    ]
    diagnostics = report.get("events", []) + report.get("warnings", [])
    tokens = {
        "TITLE": title,
        "HOST": " · ".join(html(item) for item in meta if item),
        "CONFIG": "".join(f'<li>{html(pill)}</li>' for pill in pills),
        "KPIS": summary_cards(report),
        "CHART": launch_chart(modes),
        "BATCH": table(("Mode", "Batch (ms)", "Instances/s", "Passed", "Failed"), summary_rows),
        "SPANS": span_table(modes),
        "BUILD": table(("Agent", "Archive source", "Tarball", "Registered EROFS", "Pack (ms)",
                        "Guest pack + upload (ms)", "EROFS + SHA-256 (ms)"), build_rows),
        "CHANGE": table(("Change", "Matrix-VM", "Pre-baked T × A", "Dynamic loading"),
                        ((html(row["change"]), html(row["matrix_vm"]),
                          html(f'{row["pre_baked"]} combined image rebuilds'), html(row["dynamic"]))
                         for row in report.get("change_cost", []))),
        "STORAGE": table(("Task storage", "Bytes"), [
            ("All referenced layers", byte_size(storage.get("naive_task_bytes"))),
            ("Unique layers by SHA-256", byte_size(storage.get("unique_task_bytes"))),
            ("Deduplicated savings", byte_size(storage.get("task_dedup_saved_bytes"))),
        ]),
        "PROJECTION": table(("Layout", "Task layers", "Agent artifacts", "Persistent",
                             "Guest copies", "Total"),
                            ((html(row["layout"]), *(byte_size(row.get(key)) for key in
                                                      ("task_bytes", "agent_bytes", "persistent_bytes",
                                                       "guest_duplicate_bytes", "total_bytes")))
                             for row in projection.get("rows", []))),
        "COMBINATIONS": number(projection.get("combinations", 10000), 0),
        "ASSUMPTIONS": "".join(f"<li>{html(item)}</li>" for item in projection.get("assumptions", [])),
        "INSTANCES": instance_table(config, modes),
        "DIAGNOSTICS": ('<aside class="panel"><h2>Run notes</h2><ul>' +
                        "".join(f"<li>{html(item)}</li>" for item in diagnostics) + "</ul></aside>"
                        if diagnostics else ""),
        # Prevent embedded text from closing the raw script element.
        "REPORT_DATA": json.dumps(report, ensure_ascii=True, allow_nan=False).replace("<", r"\u003c"),
    }
    path = template_path or Path(__file__).with_name("report_template.html")
    return re.sub(r"/\*__([A-Z_]+)__\*/", lambda match: tokens[match[1]],
                  path.read_text(encoding="utf-8"))


def main(argv=None):
    args = parse_args(argv)
    try:
        if args.render_only:
            report = json.loads(args.render_only.read_text(encoding="utf-8"))
            json_path = args.render_only
        else:
            report = run_benchmark(args)
            json_path = args.output_dir / "report.json"
        rendered = render_html(report)
        args.output_dir.mkdir(parents=True, exist_ok=True)
        if not args.render_only:
            json_path.write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
        html_path = args.output_dir / "report.html"
        html_path.write_text(rendered, encoding="utf-8")
    except KeyboardInterrupt:
        print("Benchmark interrupted.", file=sys.stderr)
        return 130
    except (OSError, RuntimeError, ValueError, KeyError, TypeError) as error:
        print(f"bench-report: {error}", file=sys.stderr)
        return 1
    if not args.render_only:
        for mode, batch in report["modes"].items():
            print(f'{MODES[mode]}  {batch["succeeded"]} passed, {batch["failed"]} failed'
                  f'  ·  {number(batch["instances_per_sec"])} instances/s')
        for warning in report["warnings"]:
            print(warning, file=sys.stderr)
    print(f"JSON  {json_path}\nHTML  {html_path}")
    if args.render_only:
        return 0
    return int(any(not getattr(args, f"skip_{mode}") and (mode not in report["modes"] or
                   report["modes"][mode]["failed"]) for mode in MODES))


if __name__ == "__main__":
    sys.exit(main())
