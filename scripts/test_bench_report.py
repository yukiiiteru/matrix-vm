"""Offline tests for the benchmark runner and report template."""

from contextlib import redirect_stderr
from html.parser import HTMLParser
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).with_name("bench-report.py")
SPEC = importlib.util.spec_from_file_location("bench_report", SCRIPT)
bench_report = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bench_report)


class CliTests(unittest.TestCase):
    def test_launch_uses_run_for_new_sandboxes_and_templates(self):
        args = bench_report.parse_args(["--tasks", "alpha", "--agents", "a", "--skip-restore"])
        matrix = bench_report.Matrix(args)
        for options, flags in [
            ({"task": "alpha", "agent": "a"}, ("--task", "alpha", "--agent", "a")),
            ({}, ("--template",)),
        ]:
            with self.subTest(flags=flags), patch.object(matrix, "call",
                    return_value={"vm": {"state": "Running"}}) as cli:
                with matrix.launch("example", **options) as (vm_id, _):
                    cli.assert_called_once_with("run", *flags, *matrix.resources, "--name", vm_id)

    def test_defaults_and_socket_environment(self):
        with patch.dict(os.environ, {"MATRIXVM_SOCKET": "/tmp/custom.sock"}):
            args = bench_report.parse_args(["--tasks", "alpha, beta", "--agents", "a",
                                            "--snapshot", "template"])
        self.assertEqual(args.tasks, ["alpha", "beta"])
        self.assertEqual(args.agents, ["a"])
        self.assertEqual(args.socket, "/tmp/custom.sock")
        self.assertEqual((args.concurrency, args.vcpus, args.mem_mib), (2, 2, 1024))
        self.assertEqual((args.cmd, args.host_bind, args.empty_agent),
                         ("true", "172.26.0.1", "empty-agent"))
        self.assertEqual(args.output_dir.parent, Path("bench-results"))

    def test_inputs_and_skip_restore(self):
        args = bench_report.parse_args([
            "--tasks", "alpha", "--agents", "a,b", "--skip-restore", "--skip-baseline",
            "--agent-tarball", "a=a.tar.gz", "--agent-tarball", "b=/b.tar.gz",
            "--agent-dir", "b=path with spaces", "--matrixvm", "/tmp/matrixvm",
            "--data-dir", "/tmp/data", "--output-dir", "/tmp/results",
        ])
        self.assertTrue(args.skip_restore)
        self.assertTrue(args.skip_baseline)
        self.assertEqual(args.agent_tarball, {"a": Path("a.tar.gz"), "b": Path("/b.tar.gz")})
        self.assertEqual(args.agent_dir, {"b": Path("path with spaces")})
        self.assertEqual(args.matrixvm, "/tmp/matrixvm")
        self.assertEqual(args.data_dir, Path("/tmp/data"))
        self.assertEqual(args.output_dir, Path("/tmp/results"))

    def test_missing_and_invalid_arguments(self):
        valid = ["--tasks", "alpha", "--agents", "a", "--snapshot", "template"]
        for argv in ([], valid[:-2], [*valid, "--concurrency", "0"], [*valid, "--vcpus", "256"],
                     [*valid, "--tasks", "a,a"], [*valid, "--agents", "../a"],
                     [*valid, "--agent-dir", "a="], [*valid[:-2], "--skip-restore", "--create-snapshot"]):
            with self.subTest(argv=argv), redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as error:
                    bench_report.parse_args(argv)
                self.assertEqual(error.exception.code, 2)

    def test_render_only_defaults_to_source_directory(self):
        args = bench_report.parse_args(["--render-only", "/tmp/results/sample.json"])
        self.assertEqual(args.render_only, Path("/tmp/results/sample.json"))
        self.assertEqual(args.output_dir, Path("/tmp/results"))


class StatisticsTests(unittest.TestCase):
    def test_interpolates_like_native_benchmark(self):
        result = bench_report.statistics([40, 10, None, 20, 50, 30])
        self.assertEqual(result, dict(count=5, min=10, mean=30, p50=30, p95=48, max=50))
        self.assertAlmostEqual(bench_report.statistics([2, 8])["p95"], 7.7)
        self.assertEqual(bench_report.statistics([0])["p95"], 0)
        self.assertIsNone(bench_report.statistics([None]))

    def test_baseline_percentile_segments_follow_total_rank(self):
        def row(boot, load):
            return dict(cold_boot_ms=boot, load_agent_ms=load, total_ready_ms=boot + load)

        batch = {"instances": [row(100, 1), row(10, 120), row(20, 5)]}
        self.assertEqual(bench_report.baseline_segments(batch, "p50", 101),
                         [(100, "boot"), (1, "load")])


def storage_fixture():
    return dict(tasks={"alpha": ["base", "alpha"], "beta": ["base", "beta"]},
                task_layers={
                    "base": {"bytes": 1000, "tasks": ["alpha", "beta"]},
                    "alpha": {"bytes": 100, "tasks": ["alpha"]},
                    "beta": {"bytes": 300, "tasks": ["beta"]},
                }, unique_task_bytes=1400, naive_task_bytes=2400, task_dedup_saved_bytes=1000,
                agent_erofs_bytes={"a": 40, "b": 60})


class ProjectionTests(unittest.TestCase):
    def test_projects_shared_task_layers_and_agent_copies(self):
        archives = {"a": {"tarball_bytes": 10}, "b": {"tarball_bytes": 30}}
        projected = bench_report.scale_projection(storage_fixture(), archives, 80)
        self.assertEqual((projected["tasks"], projected["agents"], projected["combinations"]),
                         (1000, 10, 10000))
        shared, prebaked, dynamic = projected["rows"]
        self.assertEqual(shared["task_bytes"], 201000)
        self.assertEqual(shared["agent_bytes"], 500)
        self.assertEqual(shared["total_bytes"], 201500)
        self.assertEqual(prebaked["total_bytes"], 12500000)
        self.assertEqual(dynamic["persistent_bytes"], 201200)
        self.assertEqual(dynamic["guest_duplicate_bytes"], 800000)
        self.assertEqual(dynamic["total_bytes"], 1001200)

    def test_preserves_missing_sizes(self):
        storage = storage_fixture()
        storage["agent_erofs_bytes"]["b"] = None
        shared, prebaked, dynamic = bench_report.scale_projection(storage, {}, None)["rows"]
        self.assertEqual(shared["task_bytes"], 201000)
        self.assertIsNone(shared["total_bytes"])
        self.assertIsNone(prebaked["total_bytes"])
        self.assertIsNone(dynamic["total_bytes"])

    def test_storage_deduplicates_by_digest_and_reuses_readable_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "readable.erofs").write_bytes(b"base")
            images = {"tasks": [
                {"name": "alpha", "layers": [{"path": "missing.erofs", "sha256": "base"}]},
                {"name": "beta", "layers": [{"path": "readable.erofs", "sha256": "base"}]},
            ], "agents": [{"name": "a", "path": "also-missing.erofs"}]}
            args = bench_report.parse_args(["--tasks", "alpha,beta", "--agents", "a",
                                            "--skip-restore", "--data-dir", tmp])
            storage = bench_report.storage_measurements(images, args)
        self.assertEqual(storage["task_layers"]["base"], {"bytes": 4, "tasks": ["alpha", "beta"]})
        self.assertEqual(storage["unique_task_bytes"], 4)
        self.assertEqual(storage["naive_task_bytes"], 8)
        self.assertIsNone(storage["agent_erofs_bytes"]["a"])


class CleanupTests(unittest.TestCase):
    def test_native_batch_only_removes_its_new_nonconflicting_ids(self):
        args = bench_report.parse_args(["--tasks", "alpha", "--agents", "a", "--skip-restore"])
        matrix = Mock(resources=("--vcpus", "2", "--mem-mib", "1024"))
        instances = [
            {"vm_id": "bench-01", "errors": []},
            {"vm_id": "bench-02", "errors": ["launch failed: HTTP 409: name already exists"]},
            {"vm_id": "bench-03", "errors": ["exec failed: HTTP 409: VM is stopping"]},
        ]
        batch = {"instances": instances}
        matrix.call.side_effect = [
            [{"id": "bench-01"}], {"batches": [batch]},
            [{"id": f"bench-0{i}"} for i in range(1, 5)],
        ]
        self.assertEqual(bench_report.native_bench(matrix, args, "cold", []), batch)
        matrix.remove.assert_called_once_with("bench-03")


class ArchiveTests(unittest.TestCase):
    def test_upload_accepts_length_and_streamed_chunks(self):
        payload = b"synthetic gzip bytes"
        for headers, wire in (
            ({"Content-Length": str(len(payload))}, payload),
            ({"Transfer-Encoding": "chunked"}, b"9\r\nsynthetic\r\nb\r\n gzip bytes\r\n0\r\n\r\n"),
        ):
            with self.subTest(headers=headers):
                handler = Mock(headers=headers, rfile=io.BytesIO(wire))
                target = io.BytesIO()
                bench_report.ArchiveHandler.read_upload(handler, target)
                self.assertEqual(target.getvalue(), payload)

    def test_truncated_upload_is_rejected(self):
        handler = Mock(headers={"Content-Length": "10"}, rfile=io.BytesIO(b"four"))
        with self.assertRaisesRegex(ValueError, "incomplete HTTP body"):
            bench_report.ArchiveHandler.read_upload(handler, io.BytesIO())


def synthetic_report():
    storage = storage_fixture()
    title = 'Synthetic <check> & </script><script src="https://invalid.test/">'
    archive = {"source": "provided directory", "tarball_bytes": 20, "pack_ms": 1, "build_ms": 12}
    baseline = dict(mode="baseline", launch_latency=bench_report.statistics([120]), batch_ms=170,
                    instances_per_sec=5.8, succeeded=1, failed=0, duplicated_bytes=80,
                    instances=[dict(task="alpha", agent="a", ok=True, total_ready_ms=120,
                                    cold_boot_ms=70, load_agent_ms=50, verify_ms=10)])
    cold = dict(mode="cold", launch_latency=bench_report.statistics([70]), total_batch_ms=90,
                instances_per_sec=0, succeeded=0, failed=1,
                instances=[dict(task="alpha", agent="a", status="failed", launch_ms=70,
                                exec_ms=5, errors=["bad <verification>"])],
                spans=[dict(clock="host", span="prepare_rw_disk", mean=4, p95=6)])
    restore = dict(mode="restore", launch_latency=bench_report.statistics([30]), total_batch_ms=40,
                   instances_per_sec=25, succeeded=1, failed=0,
                   instances=[dict(task="alpha", agent="a", status="succeeded", launch_ms=30,
                                   vcpus=2, mem_mib=1024)],
                   spans=[dict(clock="guest_monotonic", span="guest_mount_overlay", mean=2, p95=3)])
    return dict(title=title, timestamp="2026-12-06T17:00:00+08:00",
                host=dict(hostname="synthetic", cpu_cores=8, ram_bytes=8 * 1024**3,
                          kernel="Linux synthetic"),
                config=dict(tasks=["alpha"], agents=["a"], concurrency=2, vcpus=2, mem_mib=1024,
                            snapshot="base"),
                modes=dict(baseline=baseline, cold=cold, restore=restore), storage=storage,
                archives={"a": archive},
                projection=bench_report.scale_projection(storage, {"a": archive}, 80))


class ReportParser(HTMLParser):
    def __init__(self):
        super().__init__()
        self.embedded = []
        self.in_data = False
        self.scripts = []
        self.resources = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "script":
            self.scripts.append(attrs)
            self.in_data = attrs.get("id") == "report-data"
        self.resources.extend(attrs[attr] for attr in ("src", "href") if attr in attrs)

    def handle_endtag(self, tag):
        if tag == "script":
            self.in_data = False

    def handle_data(self, data):
        if self.in_data:
            self.embedded.append(data)


class HtmlTests(unittest.TestCase):
    def check_html(self, rendered, report):
        parser = ReportParser()
        parser.feed(rendered)
        parser.close()
        self.assertEqual(json.loads("".join(parser.embedded)), report)
        self.assertEqual(parser.scripts, [{"id": "report-data", "type": "application/json"}])
        self.assertFalse(parser.resources)
        for snippet in ("<!doctype html>", "Synthetic &lt;check&gt;", "<svg", 'class="load"',
                        "4.00× vs. dynamic", "2.33× vs. cold", "guest_mount_overlay",
                        "prepare_rw_disk", "1,000 × 10", "10,000", 'class="pass"', 'class="fail"',
                        "bad &lt;verification&gt;", "Per-instance matrix", "12.00"):
            self.assertIn(snippet, rendered)
        self.assertNotIn("/*__", rendered)

    def test_renders_offline_dashboard_and_escapes_embedded_json(self):
        report = synthetic_report()
        self.check_html(bench_report.render_html(report), report)

    def test_render_only_subprocess(self):
        report = synthetic_report()
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "fixture.json"
            path.write_text(json.dumps(report), encoding="utf-8")
            output = path.parent / "rendered"
            result = subprocess.run(
                [sys.executable, str(SCRIPT), "--render-only", str(path),
                 "--matrixvm", "/no/matrixvm/needed", "--output-dir", str(output)],
                capture_output=True, text=True, check=True,
            )
            self.assertIn(str(path), result.stdout)
            self.assertIn(str(output / "report.html"), result.stdout)
            self.check_html((output / "report.html").read_text(encoding="utf-8"), report)
            self.assertEqual(list(output.iterdir()), [output / "report.html"])


if __name__ == "__main__":
    unittest.main()
