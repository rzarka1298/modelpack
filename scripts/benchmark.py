"""Matched Dockerfile and modelpack packaging benchmark, using one publisher."""

import json
import shutil
import subprocess

from demo import BIN, EXAMPLE, SAMPLE, blob, cli, measured, run


def benchmark(demo):
    work = demo.work / "benchmark"
    work.mkdir()
    context = work / "context"
    context.mkdir()
    for name in ("service", "weights"):
        shutil.copytree(EXAMPLE / name, context / name)
    shutil.copy(EXAMPLE / "Dockerfile", context / "Dockerfile")
    pinned = f"oci:{demo.base}@{demo.base_id}"
    spec = (EXAMPLE / "modelpack.toml.in").read_text().replace("@BASE@", pinned)
    (context / "modelpack.toml").write_text(spec)
    (context / ".dockerignore").write_text("modelpack.toml\n")
    builder = demo.namespace + "-bench"
    node = "buildx_buildkit_" + builder + "0"
    results = {}
    run(
        [
            "docker",
            "buildx",
            "create",
            "--driver",
            "docker-container",
            "--name",
            builder,
        ]
    )
    try:
        run(["docker", "buildx", "inspect", "--bootstrap", builder])
        for version in ("v1", "v2"):
            if version == "v2":
                shutil.copyfile(
                    EXAMPLE / "variants/response-v2.tmpl",
                    context / "service/response.tmpl",
                )
            expected = "setosa" if version == "v1" else '{"prediction":"setosa"}'
            repo = demo.repo("bench-modelpack")
            cache = work / "modelpack-cache"
            release, modelpack = measured(
                [BIN, "--cache", cache, "build", "--file", context / "modelpack.toml"]
            )
            modelpack["push"] = json.loads(
                cli(cache, "push", release, "--tag", f"{repo}:{version}")
            )
            assert demo.predict(repo, release, SAMPLE) == expected

            layout = work / ("docker-" + version)
            _, docker = measured(
                [
                    "docker",
                    "buildx",
                    "build",
                    "--builder",
                    builder,
                    "--platform",
                    "linux/arm64",
                    "--build-context",
                    f"runtime=oci-layout://{demo.base}@{demo.base_id}",
                    "--build-arg",
                    "BASE=runtime",
                    "--build-arg",
                    "SOURCE_DATE_EPOCH=0",
                    "--provenance=false",
                    "--sbom=false",
                    "--output",
                    f"type=oci,tar=false,dest={layout},compression=gzip,compression-level=6,rewrite-timestamp=true",
                    context,
                ]
            )
            # Cumulative builder-container high-water mark, including bootstrap.
            # Report independently of the client and never add their peak values.
            docker["builder_cumulative_peak_bytes"] = int(
                run(
                    [
                        "docker",
                        "exec",
                        node,
                        "sh",
                        "-ec",
                        "cat /sys/fs/cgroup/memory.peak 2>/dev/null || cat /sys/fs/cgroup/memory/memory.max_usage_in_bytes",
                    ]
                )
            )
            entries = json.loads((layout / "index.json").read_bytes())["manifests"]
            assert len(entries) == 1
            digest = entries[0]["digest"]
            manifest = json.loads(blob(layout, digest).read_bytes())
            assert len(manifest["layers"]) == 3
            docker["layer_digests"] = [d["digest"] for d in manifest["layers"]]
            if version == "v2":
                previous = results["v1"]["docker"]["layer_digests"]
                assert docker["layer_digests"][:2] == previous[:2]
                assert docker["layer_digests"][2] != previous[2]
            repo = demo.repo("bench-docker")
            docker["push"] = json.loads(
                cli(
                    work / "publish-cache",
                    "push",
                    f"oci:{layout}@{digest}",
                    "--tag",
                    f"{repo}:{version}",
                )
            )
            assert demo.predict(repo, digest, SAMPLE) == expected
            results[version] = {"modelpack": modelpack, "docker": docker}
    finally:
        subprocess.run(["docker", "buildx", "rm", builder], check=True)
    return results
