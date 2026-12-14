"""Verify the read-only Deployment baseline and roll out an existing registry demo."""

import argparse
import json
import os
import subprocess
import tempfile
import uuid
from pathlib import Path

from demo import BIN, EXAMPLE, ROOT, SAMPLE, run

NODE_IMAGE = "kindest/node:v1.35.0@sha256:452d707d4862f52530247495d180205e029056831160e22870e37e3f6c1ac31f"


def connect_registry(cluster, address):
    registry = run(["docker", "compose", "ps", "-q", "registry"], cwd=ROOT)
    networks = json.loads(run(["docker", "inspect", registry]))[0]["NetworkSettings"][
        "Networks"
    ]
    # Attach only the disposable node to the registry's Compose network.
    network = next(
        name for name, net in networks.items() if "registry" in (net["Aliases"] or [])
    )
    node = cluster + "-control-plane"
    run(["docker", "network", "connect", network, node])
    directory = f"/etc/containerd/certs.d/{address}"
    run(["docker", "exec", node, "mkdir", "-p", directory])
    run(
        ["docker", "exec", "-i", node, "cp", "/dev/stdin", directory + "/hosts.toml"],
        input='[host."http://registry:5000"]\n  capabilities = ["pull", "resolve"]\n',
    )


def reader_config(kubectl, namespace, directory):
    kubectl("create", "serviceaccount", "reader")
    kubectl(
        "create",
        "role",
        "reader",
        "--verb=get",
        "--resource=deployments.apps",
        "--resource-name=iris",
    )
    kubectl(
        "create",
        "rolebinding",
        "reader",
        "--role=reader",
        f"--serviceaccount={namespace}:reader",
    )
    # Retain only the public cluster endpoint and CA alongside the reader token.
    config = json.loads(
        kubectl("config", "view", "--minify", "--flatten", "--raw", "-o", "json")
    )
    config["users"] = [
        {
            "name": "reader",
            "user": {"token": kubectl("create", "token", "reader", "--duration=10m")},
        }
    ]
    config["contexts"][0]["context"]["user"] = "reader"
    path = directory / "reader.json"
    path.write_text(json.dumps(config))
    return path


def verify(work, releases, cluster, directory, admin_config):
    context = "kind-" + cluster
    namespace = "modelpack"
    repo = releases["v1"]["push"]["destination"].rsplit(":", 1)[0]
    pinned = {v: repo + "@" + releases[v]["digest"] for v in ("v1", "v2")}

    def kubectl(*args, **kwargs):
        return run(
            [
                "kubectl",
                "--kubeconfig",
                admin_config,
                "--context",
                context,
                "-n",
                namespace,
                *args,
            ],
            **kwargs,
        )

    def smoke(version, expected):
        kubectl("rollout", "status", "deployment/iris", "--timeout=180s")
        pods = json.loads(kubectl("get", "pods", "-l", "app=iris", "-o", "json"))[
            "items"
        ]
        active = [pod for pod in pods if not pod["metadata"].get("deletionTimestamp")]
        assert len(active) == 1, "expected a single active replica after rollout"
        pod = active[0]
        status = next(
            c for c in pod["status"]["containerStatuses"] if c["name"] == "classifier"
        )
        assert status["ready"] and status["imageID"].endswith(
            releases[version]["digest"]
        ), status
        prediction = kubectl(
            "exec",
            pod["metadata"]["name"],
            "-c",
            "classifier",
            "--",
            "/bin/iris",
            "/weights/model.json",
            "/service/response.tmpl",
            *SAMPLE,
        )
        assert prediction == expected, prediction
        print(f"{version}: {prediction} ({status['imageID']})", flush=True)
        return {"image_id": status["imageID"], "prediction": prediction}

    connect_registry(cluster, repo.split("/", 1)[0])
    kubectl("create", "namespace", namespace)
    template = (EXAMPLE / "kubernetes.yaml").read_text()
    kubectl("apply", "-f", "-", input=template.replace("@PINNED_IMAGE@", pinned["v1"]))
    v1 = smoke("v1", "setosa")
    reader = reader_config(kubectl, namespace, directory)
    cmd = [
        BIN,
        "--cache",
        work / "cache",
        "plan",
        releases["v2"]["digest"],
        "--context",
        context,
        "--namespace",
        namespace,
        "--deployment",
        "iris",
        "--container",
        "classifier",
        "--tag",
        repo + ":v2",
    ]
    plan = json.loads(run(cmd, env={**os.environ, "KUBECONFIG": str(reader)}))
    assert (
        plan["baseline_source"]["state"] == "desired"
        and plan["baseline_source"]["image"] == pinned["v1"]
    )
    assert plan["baseline"] == releases["v1"]["digest"]
    assert {c["name"]: c["status"] for c in plan["components"]} == {
        "runtime[0]": "unchanged",
        "weights": "unchanged",
        "service": "changed",
    }
    assert plan["missing_layer_bytes"] == 0
    print(
        "Desired baseline is v1; only service changed; 0 missing layer bytes.",
        flush=True,
    )
    kubectl("set", "image", "deployment/iris", "classifier=" + pinned["v2"])
    v2 = smoke("v2", '{"prediction":"setosa"}')
    report = work / "kubernetes-results.json"
    report.write_text(json.dumps({"v1": v1, "plan": plan, "v2": v2}, indent=2) + "\n")
    print(f"Results: {report}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "run_directory",
        type=Path,
        help="completed HTTP registry demo artifact directory",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without Python optimization to enable acceptance checks")
    work = args.run_directory.resolve()
    results = json.loads((work / "results.json").read_text())
    if results["transport"] != "HTTP registry":
        parser.error("a live registry demo is required")
    cluster = "modelpack-" + uuid.uuid4().hex[:10]
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        config = directory / "admin.conf"
        run(
            [
                "kind",
                "create",
                "cluster",
                "--name",
                cluster,
                "--kubeconfig",
                config,
                "--image",
                NODE_IMAGE,
                "--wait",
                "120s",
            ]
        )
        try:
            verify(work, results["releases"], cluster, directory, config)
        finally:
            subprocess.run(
                [
                    "kind",
                    "delete",
                    "cluster",
                    "--name",
                    cluster,
                    "--kubeconfig",
                    config,
                ],
                check=True,
            )


if __name__ == "__main__":
    main()
