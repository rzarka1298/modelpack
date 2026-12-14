# Modelpack

Modelpack is a Rust command-line tool for previewing and publishing container releases. If a classifier changes how it formats a prediction, a reviewer can see that the response code changed, verify that the model weights stayed identical, and see how many bytes the destination registry needs. In the included demo, Modelpack predicted a 161-byte layer upload for that edit. The live registry received exactly 161 layer bytes.

## Architecture

```mermaid
flowchart TD
    spec["modelpack.toml<br/>Pinned base, component paths, startup command"]
    base["Base image<br/>Runtime layers and config"]
    source["Component directories<br/>Model weights and response code"]

    spec --> build["modelpack build"]
    base --> build
    source -->|"Pack one layer per component"| build
    build --> cache[("Local release cache<br/>Manifest, config and layers by digest")]

    cache --> plan["modelpack plan"]
    baseline["Previous image manifest"] --> plan
    deployment["Kubernetes Deployment<br/>Desired container image"] -.->|"Optional baseline by digest"| baseline
    registry[("Local OCI registry")] -->|"Blob availability"| plan
    plan --> report["Review report<br/>Changed components and missing bytes"]

    cache -->|"Load reviewed digest"| push["modelpack push"]
    push -->|"Recheck blobs, upload missing ones,<br/>then publish manifest"| registry
    registry -->|"Pull by digest"| docker["Docker runs the classifier"]
```

The release digest connects review to publication. Both commands read the same saved image, so editing a source file after `build` cannot change what `push` publishes for that digest.

## How a release works

1. **Build.** A TOML file names the components and pins the base image. Modelpack packs each directory into a repeatable layer, assembles a standard OCI container image, and saves it locally. The release digest is a fingerprint of that exact image.
2. **Plan.** Modelpack compares the named layers with a previous release and asks the target registry which blobs it already stores. This distinguishes a code change from the cost of shipping it to a particular destination.
3. **Push.** Modelpack publishes the saved release by digest. A source edit made after review cannot slip into the upload. Docker can pull that digest and run the image directly.

The first milestone runs a CPU Iris classifier on Linux ARM64 against a local registry. The runtime is written in Go. The model weights and response template occupy separate layers. Python drives the end-to-end checks and the Dockerfile comparison.

## Run the classifier from a local registry

Use a Unix host with Rust 1.89 or later, Go, curl, Python 3.12 or later, and Docker with Compose and Buildx. Docker must be able to run Linux ARM64 images. The demo builds its runtime locally. Docker may download the registry and BuildKit images on first use.

```sh
cargo build --release --locked
docker compose up -d registry
python3.12 scripts/demo.py --benchmark
```

The registry listens on 127.0.0.1 port 5500. The script creates fresh repository names each run, pulls images by manifest digest, and executes the image entrypoint with four flower measurements in centimeters. The first sample is `5.1 3.5 1.4 0.2`. V1 prints `setosa`. V2 prints `{"prediction":"setosa"}`. The script edits the response source again between building and pushing v2 and asserts the reviewed response still runs.

The same command tests a retry, publication to an empty repository, a clean-cache rebuild, and a weights-only v3 release. For the boundary sample `7.0 3.2 4.7 1.4`, v2 predicts `virginica` and v3 predicts `versicolor`. Each run prints its artifact directory under `.demo/`, including the release digests and byte counts in `results.json`. Omit `--benchmark` to run just the classifier workflow. Use `docker compose stop registry` to stop the registry.

## Use the CLI directly

The demo writes a complete `modelpack.toml` with the runtime manifest digest. Its `clean-inputs` directory preserves the reviewed v2 sources. From the project root, set `RUN` to the artifact directory printed by the demo and `V1` to the v1 manifest digest from its report.

```sh
MP=./target/release/modelpack
V2=$("$MP" --cache "$RUN/cache" build --file "$RUN/clean-inputs/modelpack.toml")
"$MP" --cache "$RUN/cache" plan "$V2" --against "$V1" --tag 127.0.0.1:5500/manual/iris:v2
"$MP" --cache "$RUN/cache" push "$V2" --tag 127.0.0.1:5500/manual/iris:v2
docker pull --platform linux/arm64 "127.0.0.1:5500/manual/iris@$V2"
docker run --rm --platform linux/arm64 "127.0.0.1:5500/manual/iris@$V2" 5.1 3.5 1.4 0.2
```

A baseline can also be a tagged or digest-pinned registry image. A component can be unchanged and still need uploading to a fresh repository. The plan reports both facts. Push rechecks each unique blob and counts its payload once. The config and final manifest have separate byte counts. Counts exclude HTTP headers and transport overhead.

Each release has an OCI layout at `CACHE/releases/<manifest hex>/`. Build retains the base layers, config and component blobs. Pushing by digest is independent of the source tree. A filesystem destination uses `oci:/path/to/repository:tag`; the HTTP transport supports unauthenticated loopback registries. Build accepts single-platform OCI manifests with gzip or uncompressed base layers. Modelpack appends the component layers and DiffIDs in declaration order, preserves the base runtime config, and replaces the startup command.

Component archives use sorted UTF-8 paths, preserved permission bits, zero timestamps and numeric ownership, POSIX ustar headers, and gzip level 6. The cache key incorporates the uncompressed tar digest and packing profile. Modelpack spools the tar to disk, verifies the cached blob on a hit, and streams compression on a miss. Package regular files and directories under distinct, non-overlapping destinations. Symlinks, devices, whiteout names, and paths or file sizes outside ustar limits produce an error.

## Plan against a Kubernetes Deployment

Use a Deployment when you want to compare a candidate with the image that Kubernetes is configured to run. Supply the context, namespace, Deployment, and regular container explicitly. In this example, `RUN` is the registry demo's artifact directory, `V2` is its candidate digest, `CONTEXT` selects the cluster, and `DEST` is the destination tag.

```sh
./target/release/modelpack --cache "$RUN/cache" plan "$V2" \
  --context "$CONTEXT" --namespace modelpack --deployment iris --container classifier \
  --tag "$DEST"
```

Modelpack calls `kubectl get deployment.apps/iris` using your kubeconfig. The workload permission it needs is `get` on that named Deployment. The selected container's image must include a SHA-256 digest in a supported loopback registry. A tag-only image produces an error. The JSON report identifies the selected workload in `baseline_source` and labels its pod template as **desired state**. During a rollout, individual pods may still run the previous image. [Kubernetes Deployments](https://kubernetes.io/docs/concepts/workloads/controllers/deployment/)

To reproduce the rollout locally, complete the registry demo above, keep the Compose registry running, and install `kind` and `kubectl`. Pass the artifact directory to the demo script.

```sh
python3.12 scripts/kubernetes_demo.py "$RUN"
```

The script creates a disposable single-node Linux ARM64 kind cluster with its own kubeconfig. It deploys v1, runs the plan with a read-only service account, and uses separate admin credentials for `kubectl set image`. After each rollout it checks the ready pod's image ID and executes the packaged classifier. The demo uses a BusyBox init container to supply a sleep command because the classifier normally exits after one prediction.

In the verified run, v1 returned `setosa`. Planning v2 reported a changed response layer, identical runtime and weights, and **zero missing layer bytes** because v2 had already been published to that repository. The v2 pod returned `{"prediction":"setosa"}` for the same input. Registry upload estimates describe the destination repository. Each Kubernetes node has its own pull cache. The script saves the plan and observed predictions to `$RUN/kubernetes-results.json` and removes its cluster. [kind local registry setup](https://kind.sigs.k8s.io/docs/user/local-registry/)

## Verification without Docker

```sh
cargo test --locked
cargo build --locked --release
python3.12 scripts/demo.py --offline
```

Offline mode publishes to repository-scoped OCI directories, reads back by digest, verifies every layer and DiffID, and checks the packaged executable is an AArch64 ELF. It runs the packaged weights and response code using a host build of the same inference runtime. Container execution and registry HTTP behavior require the Docker run above.

## Benchmark and observed results

The Dockerfile uses the same pinned runtime, weights and service directories, and one COPY per component. The benchmark starts with an empty Modelpack cache and a fresh BuildKit builder. Both tools use a local base layout, then reuse their respective caches for the response-only v2 build. Both emit OCI layouts. The same publisher transfers each tool's images to its own initially empty repository. The script checks predictions for both tools and verifies Docker also reuses the runtime and weights layers.

The report records packaging wall time, host client peak RSS, BuildKit's cumulative cgroup memory high-water mark, and layer/config/manifest payload bytes separately. BuildKit's memory figure includes bootstrap and preceding builds. Timings exclude base compilation, builder startup, pushing and prediction. A single run is a smoke benchmark.

The following measurements came from a live Linux ARM64 registry run on Apple Silicon with Docker Engine 29.8.0. Both tools reused the runtime and weights layers for v2. Modelpack uploaded 161 compressed response-layer bytes and the Dockerfile build uploaded 171.

| Release | Packager | Packaging time | Peak client RSS (bytes) | BuildKit cumulative peak (bytes) | Layer bytes uploaded |
| --- | --- | ---: | ---: | ---: | ---: |
| v1 | Modelpack | 8.8 ms | 2,916,352 | — | 1,179,191 |
| v1 | Dockerfile | 405.3 ms | 66,650,112 | 62,312,448 | 1,179,205 |
| v2 | Modelpack | 8.2 ms | 2,883,584 | — | 161 |
| v2 | Dockerfile | 295.8 ms | 64,126,976 | 66,211,840 | 171 |

V2 planned and uploaded 161 layer bytes, plus 510 config bytes and an 832-byte manifest. A retry uploaded zero layer and config bytes. An empty repository required all 1,179,215 layer bytes. A clean rebuild reproduced the reviewed digest, `sha256:d23c193c9fa584a44947bb552e1b492cec921c7be82ab957c411793948d1e746`. Docker pulled that digest after a post-build source edit and returned `{"prediction":"setosa"}`.

## Model and specifications

The included weights are nearest-centroid means trained on scikit-learn's copy of Fisher's Iris dataset. V1 and v2 use every row. V3 uses every second row within each class. Run `python3 examples/iris/train.py` with scikit-learn installed to regenerate both weights files. Inference requires only the packaged executable, weights and Go response template. Dataset attribution ships with the weights. [UCI Iris dataset and license](https://archive.ics.uci.edu/dataset/53/iris)

Image assembly and registry operations follow the OCI specifications. The benchmark uses Buildx's OCI directory exporter and digest-pinned named build context. [OCI Image Specification](https://github.com/opencontainers/image-spec) · [OCI Distribution Specification](https://github.com/opencontainers/distribution-spec) · [Docker OCI exporter](https://docs.docker.com/build/exporters/oci-docker/) · [Buildx named contexts](https://docs.docker.com/reference/cli/docker/buildx/build/#additional-build-contexts---build-context)
