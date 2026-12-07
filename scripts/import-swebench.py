#!/usr/bin/env python3
"""Pull SWE-bench Lite OCI images from Docker Hub, deduplicate & convert each
unique layer directly to RO EROFS via `mkfs.erofs --tar=f --ungzip --aufs`,
and register them in matrixvmd via `matrixvm image create-task`.
"""
import argparse
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import urllib.request

DEFAULT_TASKS = [
    ("swe-astropy-12907", "swebench/sweb.eval.x86_64.astropy_1776_astropy-12907"),
    ("swe-astropy-14182", "swebench/sweb.eval.x86_64.astropy_1776_astropy-14182"),
    ("swe-django-10914", "swebench/sweb.eval.x86_64.django_1776_django-10914"),
    ("swe-django-10924", "swebench/sweb.eval.x86_64.django_1776_django-10924"),
    ("swe-django-11001", "swebench/sweb.eval.x86_64.django_1776_django-11001"),
]

ACCEPT = (
    "application/vnd.oci.image.index.v1+json, "
    "application/vnd.docker.distribution.manifest.list.v2+json, "
    "application/vnd.docker.distribution.manifest.v2+json, "
    "application/vnd.oci.image.manifest.v1+json"
)


def get_token(repo: str) -> str:
    url = f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"
    with urllib.request.urlopen(url) as resp:
        return json.load(resp)["token"]


def get_json(url: str, token: str, accept: str | None = None) -> dict:
    headers = {"Authorization": f"Bearer {token}"}
    if accept:
        headers["Accept"] = accept
    req = urllib.request.Request(url, headers=headers)
    with urllib.request.urlopen(req) as resp:
        return json.load(resp)


def download_blob(repo: str, digest: str, dest: pathlib.Path, size: int) -> None:
    if dest.exists() and dest.stat().st_size == size:
        return
    dest.parent.mkdir(parents=True, exist_ok=True)
    tmp = dest.with_suffix(".part")
    token = get_token(repo)
    url = f"https://registry-1.docker.io/v2/{repo}/blobs/{digest}"
    print(f"  [download] {digest[:19]} ({size / 1024 / 1024:.1f} MiB) ...", flush=True)
    subprocess.run(
        [
            "curl",
            "-fsSL",
            "--retry",
            "5",
            "--retry-all-errors",
            "--retry-delay",
            "2",
            "-H",
            f"Authorization: Bearer {token}",
            "-o",
            str(tmp),
            url,
        ],
        check=True,
    )
    tmp.replace(dest)


def convert_layer_to_erofs(tar_gz: pathlib.Path, erofs_path: pathlib.Path) -> None:
    if erofs_path.exists() and erofs_path.stat().st_size > 0:
        return
    erofs_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = erofs_path.with_suffix(".erofs.tmp")
    if tmp.exists():
        tmp.unlink()
    print(f"  [mkfs.erofs] {erofs_path.name} ...", flush=True)
    subprocess.run(
        [
            "mkfs.erofs",
            "--quiet",
            "--tar=f",
            "--ungzip",
            "--aufs",
            str(tmp),
            str(tar_gz),
        ],
        check=True,
    )
    tmp.replace(erofs_path)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--socket",
        default=os.environ.get("MATRIXVM_SOCKET", "/run/matrix-vm/matrixvmd.sock"),
    )
    parser.add_argument("--cli", default="./target/release/matrixvm")
    parser.add_argument("--cache-dir", default="./data/oci-cache")
    parser.add_argument("--tag", default="latest", help="OCI image tag to pull")
    parser.add_argument(
        "--task",
        action="append",
        metavar="NAME=REPO",
        help="Repeatable task mapping (defaults to first 5 SWE-bench Lite tasks)",
    )
    args = parser.parse_args()

    tasks = DEFAULT_TASKS
    if args.task:
        tasks = []
        for item in args.task:
            if "=" not in item:
                parser.error(f"invalid --task {item!r}: expected NAME=REPO")
            task_name, repo = item.split("=", 1)
            tasks.append((task_name, repo))

    cache = pathlib.Path(args.cache_dir).resolve()
    blobs_dir = cache / "blobs"
    erofs_dir = cache / "erofs"
    empty_dir = cache / "empty-top"
    empty_dir.mkdir(parents=True, exist_ok=True)

    for task_name, repo in tasks:
        print(f"\n=== Importing {task_name} ({repo}:{args.tag}) ===", flush=True)
        token = get_token(repo)
        man = get_json(f"https://registry-1.docker.io/v2/{repo}/manifests/{args.tag}", token, ACCEPT)
        if "manifests" in man:
            amd64 = [m for m in man["manifests"] if m.get("platform", {}).get("architecture") == "amd64"][0]
            man = get_json(f"https://registry-1.docker.io/v2/{repo}/manifests/{amd64['digest']}", token, ACCEPT)
        cfg = get_json(f"https://registry-1.docker.io/v2/{repo}/blobs/{man['config']['digest']}", token)
        workdir = (cfg["config"].get("WorkingDir") or "/testbed").rstrip("/") or "/"
        env_list = cfg["config"].get("Env") or []
        # Prepend testbed conda env to PATH so python/pytest work directly in /testbed.
        updated_env = []
        saw_path = False
        for entry in env_list:
            if entry.startswith("PATH="):
                updated_env.append("PATH=/opt/miniconda3/envs/testbed/bin:" + entry[5:])
                saw_path = True
            else:
                updated_env.append(entry)
        if not saw_path:
            updated_env.append("PATH=/opt/miniconda3/envs/testbed/bin:/opt/miniconda3/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")

        layer_erofs = []
        for layer in man["layers"]:
            digest = layer["digest"]
            hex_id = digest.split(":", 1)[1]
            blob = blobs_dir / f"{hex_id}.tar.gz"
            erofs = erofs_dir / f"{hex_id}.erofs"
            download_blob(repo, digest, blob, layer["size"])
            convert_layer_to_erofs(blob, erofs)
            layer_erofs.append(erofs)

        cmd = [
            args.cli,
            "--socket",
            args.socket,
            "image",
            "create-task",
            task_name,
            "--from-dir",
            str(empty_dir),
            "--workdir",
            workdir,
        ]
        for erofs in layer_erofs:
            cmd.extend(["--base-layer", str(erofs)])
        for entry in updated_env:
            cmd.extend(["--env", entry])

        res = subprocess.run(cmd, text=True, capture_output=True)
        if res.returncode == 0:
            print(res.stdout.strip(), flush=True)
        elif "already exists" in res.stderr:
            print(f"  (already registered: {task_name})", flush=True)
        else:
            print(res.stdout, file=sys.stderr)
            print(res.stderr, file=sys.stderr)
            sys.exit(res.returncode)

    print(f"\nAll {len(tasks)} task(s) imported!", flush=True)


if __name__ == "__main__":
    main()
