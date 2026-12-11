#!/usr/bin/env python3
"""Exercise immutable classifier releases using an HTTP registry or OCI layouts."""
import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = ROOT / "examples/iris"
BIN = ROOT / "target/release/modelpack"
MEDIA = "application/vnd.oci.image."
SAMPLE = ["5.1", "3.5", "1.4", "0.2"]
BOUNDARY = ["7.0", "3.2", "4.7", "1.4"]


def run(args, **kwargs):
    return subprocess.check_output(list(map(str, args)), text=True, **kwargs).strip()


def blob(root, digest):
    algo, value = digest.split(":")
    assert algo == "sha256" and len(value) == 64 and int(value, 16) >= 0
    return root / "blobs/sha256" / value


def empty_base(directory):
    """Bootstrap an OCI scratch layout for the statically linked Linux runtime."""

    def put(value, media):
        data = json.dumps(value, separators=(",", ":")).encode()
        digest = "sha256:" + hashlib.sha256(data).hexdigest()
        path = blob(directory, digest)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return {"mediaType": MEDIA + media, "digest": digest, "size": len(data)}

    config = put(
        {
            "os": "linux",
            "architecture": "arm64",
            "config": {},
            "rootfs": {"type": "layers", "diff_ids": []},
            "history": [],
        },
        "config.v1+json",
    )
    manifest = put(
        {
            "schemaVersion": 2,
            "mediaType": MEDIA + "manifest.v1+json",
            "config": config,
            "layers": [],
        },
        "manifest.v1+json",
    )
    (directory / "index.json").write_text(
        json.dumps({"schemaVersion": 2, "manifests": [manifest]})
    )
    (directory / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')
    return f"oci:{directory}@{manifest['digest']}"


def cli(cache, *args):
    return run([BIN, "--cache", cache, *args])


def prepare(work):
    inputs = work / "inputs"
    inputs.mkdir()
    for component in ("service", "weights"):
        shutil.copytree(EXAMPLE / component, inputs / component)
    shutil.copy(EXAMPLE / "Dockerfile", inputs / "Dockerfile")
    base = work / "base"
    runtime = base / "runtime"
    runtime.mkdir(parents=True)
    go = [
        "go",
        "build",
        "-trimpath",
        "-buildvcs=false",
        "-ldflags=-s -w -buildid=",
        "-o",
    ]
    env = {
        **os.environ,
        "CGO_ENABLED": "0",
        "GOTOOLCHAIN": "local",
        "GOCACHE": os.environ.get("GOCACHE", str(ROOT / ".demo/go-cache")),
    }
    run(
        [*go, runtime / "iris", EXAMPLE / "runtime/main.go"],
        env={**env, "GOOS": "linux", "GOARCH": "arm64"},
    )
    shutil.copyfile(EXAMPLE / "runtime/LICENSE-Go", runtime / "LICENSE-Go")
    spec = base / "modelpack.toml"
    spec.write_text(
        f'platform = "linux/arm64"\nbase = "{empty_base(base / "scratch")}"\n'
        'command = ["/bin/iris"]\n[[components]]\nname = "runtime"\n'
        'source = "runtime"\ndest = "/bin"\n'
    )
    base_id = cli(base / "cache", "build", "--file", spec)
    layout = base / "cache/releases" / base_id.split(":")[1]
    pinned = f"oci:{layout}@{base_id}"
    (inputs / "modelpack.toml").write_text(
        (EXAMPLE / "modelpack.toml.in").read_text().replace("@BASE@", pinned)
    )
    return inputs, layout, base_id


def measured(cmd):
    """Measure a single packaging client's wall time and maximum resident set."""
    start = time.perf_counter()
    with tempfile.TemporaryFile() as out:
        with subprocess.Popen(list(map(str, cmd)), stdout=out) as p:
            _, status, usage = os.wait4(p.pid, 0)
            p.returncode = os.waitstatus_to_exitcode(status)
            if p.returncode:
                raise subprocess.CalledProcessError(p.returncode, cmd)
        elapsed = time.perf_counter() - start
        out.seek(0)
        return out.read().decode().strip(), {
            "package_seconds": round(elapsed, 6),
            "client_peak_rss_bytes": usage.ru_maxrss
            * (1 if sys.platform == "darwin" else 1024),
        }


class Demo:
    def __init__(self, work, offline, registry):
        self.work, self.offline, self.registry = work, offline, registry
        self.inputs, self.base, self.base_id = prepare(work)
        self.cache = work / "cache"
        self.namespace = "iris-" + uuid.uuid4().hex[:12]
        self.results = {
            "transport": "OCI layout" if offline else "HTTP registry",
            "platform": "linux/arm64",
            "base": self.base_id,
            "host": platform.platform(),
            "releases": {},
        }
        if offline:
            self.host_runtime = work / "native-iris"
            run(
                [
                    "go",
                    "build",
                    "-trimpath",
                    "-o",
                    self.host_runtime,
                    EXAMPLE / "runtime/main.go",
                ],
                env={
                    **os.environ,
                    "GOTOOLCHAIN": "local",
                    "GOCACHE": str(ROOT / ".demo/go-cache"),
                },
            )
        else:
            # Import the same base into the loopback registry so build exercises digest-pinned pulls.
            cli(
                work / "base/cache",
                "push",
                self.base_id,
                "--tag",
                self.repo("base") + ":runtime",
            )
            spec = self.inputs / "modelpack.toml"
            spec.write_text(
                spec.read_text().replace(f"oci:{self.base}", self.repo("base"))
            )

    def repo(self, name):
        if self.offline:
            return f"oci:{self.work / 'repositories' / name}"
        return f"{self.registry}/{self.namespace}/{name}"

    def build(self, version):
        release, metrics = measured(
            [
                BIN,
                "--cache",
                self.cache,
                "build",
                "--file",
                self.inputs / "modelpack.toml",
            ]
        )
        self.results["releases"][version] = {"digest": release, **metrics}
        print(f"{version} built {release}", flush=True)
        return release

    def push(self, release, dest):
        return json.loads(cli(self.cache, "push", release, "--tag", dest))

    def plan(self, release, baseline, dest):
        return json.loads(
            cli(self.cache, "plan", release, "--against", baseline, "--tag", dest)
        )

    def predict(self, repo, release, sample):
        if not self.offline:
            pinned = f"{repo}@{release}"
            run(["docker", "pull", "--platform=linux/arm64", pinned])
            return run(
                ["docker", "run", "--rm", "--platform=linux/arm64", pinned, *sample]
            )
        # Read by digest solely from the destination. Use the host build of the same
        # runtime to exercise packaged inputs when a Linux container engine is unavailable.
        layout = Path(repo.removeprefix("oci:"))

        def checked(d):
            path = blob(layout, d)
            assert "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest() == d
            return path

        manifest = json.loads(checked(release).read_bytes())
        config = json.loads(checked(manifest["config"]["digest"]).read_bytes())
        with tempfile.TemporaryDirectory(dir=self.work) as folder:
            root = Path(folder)
            for d, diff_id in zip(
                manifest["layers"], config["rootfs"]["diff_ids"], strict=True
            ):
                path = checked(d["digest"])
                assert (
                    hashlib.sha256(gzip.decompress(path.read_bytes())).hexdigest()
                    == diff_id.split(":")[1]
                )
                with tarfile.open(path) as archive:
                    archive.extractall(root, filter="data")
            entry, *args = config["config"]["Entrypoint"]
            elf = (root / entry.lstrip("/")).read_bytes()
            assert elf[:4] == b"\x7fELF" and int.from_bytes(elf[18:20], "little") == 183
            return run(
                [self.host_runtime, *[root / s.lstrip("/") for s in args], *sample]
            )

    def exercise(self):
        releases = self.results["releases"]
        repo = self.repo("classifier")
        v1 = self.build("v1")
        releases["v1"]["push"] = self.push(v1, repo + ":v1")
        assert self.predict(repo, v1, SAMPLE) == "setosa"
        print("v1 prediction: setosa", flush=True)

        response = self.inputs / "service/response.tmpl"
        shutil.copyfile(EXAMPLE / "variants/response-v2.tmpl", response)
        v2 = self.build("v2")
        assert v2 != v1
        plan = self.plan(v2, repo + ":v1", repo + ":v2")
        releases["v2"]["plan"] = plan
        changes = {c["name"]: c["status"] for c in plan["components"]}
        assert changes == {
            "runtime[0]": "unchanged",
            "weights": "unchanged",
            "service": "changed",
        }
        response.write_text("edited after review\n")
        pushed = self.push(v2, repo + ":v2")
        assert (
            pushed["release"] == v2
            and plan["missing_layer_bytes"] == pushed["uploaded_layer_bytes"]
        )
        releases["v2"]["push"] = pushed
        assert self.predict(repo, v2, SAMPLE) == '{"prediction":"setosa"}'
        assert json.loads(self.predict(repo, v2, BOUNDARY))["prediction"] == "virginica"
        retry = self.push(v2, repo + ":v2")
        assert retry["uploaded_layer_bytes"] == retry["uploaded_config_bytes"] == 0
        releases["v2"]["retry"] = retry
        print(
            f"v2 prediction: {{\"prediction\":\"setosa\"}}; {pushed['uploaded_layer_bytes']} layer bytes",
            flush=True,
        )

        fresh = self.repo("fresh")
        cold = self.plan(v2, repo + ":v1", fresh + ":v2")
        assert all(not c["present"] for c in cold["components"])
        transfer = self.push(v2, fresh + ":v2")
        assert transfer["uploaded_layer_bytes"] == cold["missing_layer_bytes"]
        assert json.loads(self.predict(fresh, v2, SAMPLE))["prediction"] == "setosa"
        releases["v2"]["empty_repository"] = {"plan": cold, "push": transfer}

        shutil.copyfile(EXAMPLE / "variants/response-v2.tmpl", response)
        clean = self.work / "clean-inputs"
        shutil.copytree(self.inputs, clean)
        assert (
            cli(self.work / "clean-cache", "build", "--file", clean / "modelpack.toml")
            == v2
        )
        shutil.copyfile(
            EXAMPLE / "variants/model-v3.json", self.inputs / "weights/model.json"
        )
        v3 = self.build("v3")
        delta = self.plan(v3, repo + ":v2", repo + ":v3")
        assert [c["name"] for c in delta["components"] if c["status"] == "changed"] == [
            "weights"
        ]
        pushed = self.push(v3, repo + ":v3")
        assert pushed["uploaded_layer_bytes"] == delta["missing_layer_bytes"]
        assert (
            json.loads(self.predict(repo, v3, BOUNDARY))["prediction"] == "versicolor"
        )
        releases["v3"].update(plan=delta, push=pushed)
        self.results["checks"] = [
            "v1 prediction",
            "v2 response",
            "post-build edit",
            "idempotent push",
            "empty repository",
            "clean rebuild",
            "changed-weights prediction",
        ]
        print("v3 boundary prediction: virginica -> versicolor", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--offline",
        action="store_true",
        help="use OCI directories and a host-native prediction runner",
    )
    parser.add_argument(
        "--benchmark",
        action="store_true",
        help="also measure an isolated Docker BuildKit baseline",
    )
    parser.add_argument(
        "--registry", default="127.0.0.1:" + os.environ.get("MODELPACK_PORT", "5500")
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without Python optimization so acceptance assertions execute")
    if args.benchmark and args.offline:
        parser.error("the Docker benchmark requires the HTTP registry")
    parent = ROOT / ".demo"
    parent.mkdir(exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="run-", dir=parent))
    print(f"Artifacts: {work}", flush=True)
    demo = Demo(work, args.offline, args.registry)
    demo.exercise()
    report = work / "results.json"
    report.write_text(json.dumps(demo.results, indent=2) + "\n")
    if args.benchmark:
        from benchmark import benchmark

        demo.results["benchmark"] = benchmark(demo)
        report.write_text(json.dumps(demo.results, indent=2) + "\n")
    print(f"Results: {report}")


if __name__ == "__main__":
    main()
