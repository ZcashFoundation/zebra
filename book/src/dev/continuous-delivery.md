# Zebra Continuous Delivery

The continuous-delivery pipeline deploys every commit merged to `main` to the `stage` environment, every commit merged to [`next`](next-branch.md) to the `next` environment, and every published stable release to `prod` on Google Cloud Platform. Pre-releases (alpha, beta, and release candidates) do not auto-deploy to `prod`. PR-triggered work uses the `dev` environment.

## Topology: one zonal MIG per (environment, branch, network, zone)

The pipeline targets two GCP projects. Each network in `stage`, `next`, and `prod` deploys to three zonal Managed Instance Groups (MIGs) in `us-east1` zones `b`, `c`, and `d`. Each zonal MIG holds one Zebra instance with one stateful cache disk and one static IP.

| Trigger              | Environment label | GCP project       | MIGs per network | MIG name                                      | Stateful disk                                 |
| -------------------- | ----------------- | ----------------- | ---------------- | --------------------------------------------- | --------------------------------------------- |
| `release`            | `prod`            | `zfnd-prod-zebra` | 3 (one per zone) | `zebrad-${network}-${zone-letter}`            | `zebrad-cache-${network}-${zone-letter}`      |
| `push` to `main`     | `stage`           | `zfnd-dev-zebra`  | 3 (one per zone) | `zebrad-main-${network}-${zone-letter}`       | `zebrad-cache-main-${network}-${zone-letter}` |
| `push` to `next`     | `next`            | `zfnd-dev-zebra`  | 3 (one per zone) | `zebrad-next-${network}-${zone-letter}`       | `zebrad-cache-next-${network}-${zone-letter}` |
| `workflow_dispatch`  | `dev`, `next`, or `prod` | selected by env | 1 (user-chosen zone) | `dev`: `zebrad-${branch}-${network}-${zone-letter}`; `next` and `prod`: as above | `dev`: `zebrad-cache-${branch}-${network}-${zone-letter}`; `next` and `prod`: as above |

ADR [0006](../../../docs/decisions/devops/0006-gcp-deployment-naming.md) records the rationale; the [runbook](gcp-deployment-operations.md) covers day-to-day procedures.

## Update mechanics

The event-driven workflow builds an image with its trigger-specific inputs, then passes the complete immutable GAR `repository@sha256:...` identity to the reusable deployment workflow. Release automation can call that same deployment boundary with an image prepared earlier. Each push to `main` or `next` and each release fans out to six `deploy-nodes` jobs (2 networks × 3 zones), while a workflow_dispatch runs one job for the selected zone. Every job runs the same flow for its zonal MIG:

1. Build a new instance template with the commit's container image.
2. Ensure the zonal stateful disk exists. On first deploy, create it from the latest matching cache image. On subsequent deploys, attach the existing disk.
3. If the zonal MIG exists, run `rolling-action start-update --max-unavailable=1`. True per-zone rolling: this zone's MIG replaces its instance while the other two zones keep serving. The stateful disk persists across the replace.
4. If the zonal MIG does not exist, create it with `--size=1` and apply the stateful policy.
5. Assign the static IP when the caller passes `use_reserved_ip`: always for `push` and `release`, and for a workflow_dispatch that selects `prod` or `next`, or runs from the `main` or `next` ref. Other dev deployments get no external address (`--no-address`). Zone-to-IP mapping is deterministic: zone `b` → primary, zone `c` → secondary, zone `d` → tertiary. `next` uses its own `zebra-next-*` addresses, because it shares stage's project.

Cache images come from `zfnd-deploy-integration-tests-gcp.yml`'s `create-state-image` job. Image names encode branch, commit, state-DB version, network, and timestamp. One image per network seeds all three zones. Lookup priority in `gcp-get-cached-disks.sh`: current branch, then `main`, then any branch; most recent first. If no image exists for the current state-DB version, the lookup uses the newest image from the previous version when zebrad can upgrade it in place.

Each `deploy-nodes` cell holds its per-MIG concurrency lock through template rollout and optional application-health verification. See the [runbook](gcp-deployment-operations.md#deploy-success-has-two-stages) for details.

## Edge image

Every push to `main` also publishes a release image to the GitHub Container Registry, built with the same Dockerfile target and features as a release for `linux/amd64` and `linux/arm64`. Use it to deploy or test the tip of `main` on any host:

```bash
docker pull ghcr.io/zcashfoundation/zebra:edge
```

While the package is private, first run `docker login ghcr.io` with your GitHub username and a personal access token (classic) that has the `read:packages` scope.

`edge` always points to the tip of `main`, as soon as its build finishes. To see which commit an image contains, read its version, or its `org.opencontainers.image.revision` label for the full hash:

```bash
docker run --rm ghcr.io/zcashfoundation/zebra:edge zebrad --version
docker image inspect ghcr.io/zcashfoundation/zebra:edge \
  --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'
```

The image is for internal testing and is never published on Docker Hub. `edge` moves, so deploy from its digest (`ghcr.io/zcashfoundation/zebra@sha256:...`) when every node must run the same commit.

To rebuild it on request, run the [edge image workflow](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/edge-image.yml) from `main`:

```bash
gh workflow run edge-image.yml -R ZcashFoundation/zebra --ref main
```

It is not the image that the stage nodes run, which is in Google Artifact Registry, also has the test features, and is only built when a push changes code.

## Triggers

The workflow runs on:

- a `push` to `main` or `next` that touches Rust code, dependencies, Docker files, or the workflow itself
- a published stable `release` (pre-releases, including release candidates, are skipped)
- a `workflow_dispatch` from any branch (dispatcher picks `network`, `zone`, and `environment`)

Pull requests run only the Docker-configuration tests; they do not deploy.

For implementation details, see the [deploy workflow](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/zfnd-deploy-nodes-gcp.yml).
