# Zebra versioning and releases

This document contains the practices that we follow to provide you with a leading-edge application, balanced with stability.
We strive to ensure that future changes are always introduced in a predictable way.
We want everyone who depends on Zebra to know when and how new features are added, and to be well-prepared when obsolete ones are removed.

Before reading, you should understand [Semantic Versioning](https://semver.org/spec/v2.0.0.html) and how a [Trunk-based development](https://www.atlassian.com/continuous-delivery/continuous-integration/trunk-based-development) works

<a id="versioning"></a>

## Zebra versioning

Zebra version numbers show the impact of the changes in a release. They are composed of three parts: `major.minor.patch`.
For example, version `3.1.11` indicates major version 3, minor version 1, and patch level 11.

The version number is incremented based on the level of change included in the release.

| Level of change | Details                                                                                                                                                                                                                                                              |
| :-------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Major release   | Contains significant new features, and commonly correspond to network upgrades; some technical assistance may be needed during the update. When updating to a major release, you may need to follow the specific upgrade instructions provided in the release notes. |
| Minor release   | Contains new smaller features. Minor releases should be fully backward-compatible. No technical assistance is expected during update. If you want to use the new features in a minor release, you might need to follow the instructions in the release notes.        |
| Patch release   | Low risk, bug fix release. No technical assistance is expected during update.                                                                                                                                                                                        |

<a id="supported-releases"></a>

### Supported Releases

Every Zebra version released by the Zcash Foundation is supported up to a specific height. Each release sets its end of support height in `EOS_HEIGHT` in `zebrad/src/components/sync/end_of_support.rs`, so the length of the support window changes from release to release, and each release's notes give that height.

When the Zcash chain reaches this end of support height, `zebrad` will shut down and the binary will refuse to start.

Our process is similar to `zcashd`: <https://zcash.github.io/zcash/user/release-support.html>

Older Zebra versions that only support previous network upgrades will never be supported, because they are operating on an unsupported Zcash chain fork.

<a id="updating"></a>

### Supported update paths

You can update to any version of Zebra, provided that the following criteria are met:

- The version you want to update _to_ is supported.
- The version you want to update _from_ is within one major version of the version you want to upgrade to.

<a id="previews"></a>

### Preview releases

We let you preview what's coming with pre-releases:

| Pre-release type  | Details                                                                                                        |
| :---------------- | :------------------------------------------------------------------------------------------------------------- |
| Alpha             | An early preview of work on the [`next` branch](next-branch.md#publish-a-pre-release), tagged `X.Y.Z-alpha.N`. |
| Beta              | A release under active development and testing, from the `next` branch, tagged `X.Y.Z-beta.N`.                 |
| Release candidate | A release for final testing of new features, cut from `main` and tagged `X.Y.Z-rc.N`.                          |

Any other pre-release identifier also marks a release from `next`. Every pre-release has signed Linux binaries attached to its GitHub Release, and a Docker Hub image tagged with its exact version.

### Distribution tags

Zebra's tagging relates directly to versions published on Docker. We will reference these [Docker Hub distribution tags](https://hub.docker.com/r/zfnd/zebra/tags) throughout:

| Tag         | Description                                                        |
| :---------- | :----------------------------------------------------------------- |
| latest      | The most recent stable version.                                    |
| `<version>` | One exact release or pre-release, such as `X.Y.Z` or `X.Y.Z-rc.N`. |

The tip of `main` is not published on Docker Hub. The team tests it with the internal [edge image](continuous-delivery.md#edge-image).

### Feature Flags

To keep the `main` branch in a releasable state, experimental features must be gated behind a [Rust feature flag](https://doc.rust-lang.org/cargo/reference/features.html).
Breaking changes should also be gated behind a feature flag, unless the team decides they are urgent.
(For example, security fixes which also break backwards compatibility.)

<a id="frequency"></a>

## Release frequency

We work toward a regular schedule of releases, so that you can plan and coordinate your updates with the continuing evolution of Zebra.

<div class="alert is-helpful">

Dates are offered as general guidance and are subject to change.

</div>

In general, expect the following release cycle:

- A major release for each network upgrade, whenever there are breaking changes to Zebra (by API, severe bugs or other kind of upgrades)
- Minor releases for significant new Zebra features or severe bug fixes
- A patch release around every 6 weeks

This cadence of releases gives eager developers access to new features as soon as they are fully developed and pass through our code review and integration testing processes, while maintaining the stability and reliability of the platform for production users that prefer to receive features after they have been validated by Zcash and other developers that use the pre-release builds.

<a id="deprecation"></a>

## Deprecation practices

Sometimes "breaking changes", such as the removal of support for RPCs, APIs, and features, are necessary to:

- add new Zebra features,
- improve Zebra performance or reliability,
- stay current with changing dependencies, or
- implement changes in the \(blockchain\) itself.

To make these transitions as straightforward as possible, we make these commitments to you:

- We work hard to minimize the number of breaking changes and to provide migration tools, when possible
- We follow the deprecation policy described here, so you have time to update your applications to the latest Zebra binaries, RPCs and APIs
- If a feature has critical security or reliability issues, and we need to remove it as soon as possible, we will explain why at the top of the release notes

To help ensure that you have sufficient time and a clear path to update, this is our deprecation policy:

| Deprecation stages | Details                                                                                                                                                                                                                                                                                                                                                                                |
| :----------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Announcement       | We announce deprecated RPCs and features in the [change log](https://github.com/ZcashFoundation/zebra/blob/main/CHANGELOG.md "Zebra change log"). When we announce a deprecation, we also announce a recommended update path.                                                                                                                                                          |
| Deprecation period | When a RPC or a feature is deprecated, it is still present until the next major release. A deprecation can be announced in any release, but the removal of a deprecated RPC or feature happens only in major release. Until a deprecated RPC or feature is removed, it is maintained according to the Tier 1 support policy, meaning that only critical and security issues are fixed. |
| Rust APIs          | The Rust APIs of the Zebra crates are currently unstable and unsupported. Use the `zebrad` commands or JSON-RPCs to interact with Zebra.                                                                                                                                                                                                                                               |

<a id="process"></a>

## Release candidate & release process

The normal release path requires 2 maintainer actions:

1. Review the latest Release PR after every required check passes.
2. Approve and merge the latest commit.

Everything else is automatic. release-plz creates and updates a PR whose branch starts with `release-plz-` and carries the `release` label, the Release workflow sets its versions and changelogs from the unreleased change fragments, `PR Gate / Release readiness` validates it, and `ZcashFoundation/cargo-release` publishes from that PR's source range after merge.

### Review the Release PR

Track each release in an issue created from the [release issue template](https://github.com/ZcashFoundation/zebra/issues/new?template=release.md), and follow its checklist. It covers the preparation steps and the review of the Release PR's version bumps and changelogs.

For a `zebrad` release, the Release readiness summary shows the [operator notes](changelog-guidelines.md#part-4-github-release-format) from `.github/release-notes/zebrad.md`. Cargo Release publishes that file after merge. Correct any upgrade advice in the original fragments on the base branch so it survives a refresh. The workflow retains release candidate fragments in `.changes/rc/` until the matching stable release includes their upgrade steps.

To check the bumps, read the "Public API diff since zebrad vX" comment on the Release PR. `PR Gate / release-api-diff` refreshes it on every Release PR update with each crate's public API and dependency changes since the last zebrad release, and names any crate whose own last release is older.

### What Release Readiness Reports

Every new Release PR commit automatically runs `PR Gate / Release readiness`. The job confirms that the PR includes current `main`, then runs these checks independently, so the summary reports every outcome even when one fails:

- **Changelogs:** each released package has a non-empty versioned changelog. For `zebrad`, the generated operator notes must match the release version.
- **Versions:** each package moves to the version its change fragments plan. A new prerelease of the planned version, such as `7.0.0-rc.0` for `7.0.0`, is also accepted, unless the planned version is compatible with the current one and another workspace package depends on it. Its dependents' requirements would reject the prerelease, and the plan doesn't release them. A package that is a prerelease and has no new fragments may keep its version, graduate to its release version, or move to another prerelease. The workflow always applies the release version. To release a prerelease, such as `zebrad` `7.0.0-rc.1`, save the plan with `.github/scripts/plan-release-versions.sh <base> > releases.tsv`, change that package's version in `releases.tsv`, then run `.github/scripts/apply-release-plan.sh <base> releases.tsv` on the Release PR branch and push the result. The next workflow update replaces it with the release version.
- **Manifests:** a package whose `Cargo.toml` changes is released.
- **Fragments:** a released package has no fragments left in `.changes/unreleased`, so the next plan doesn't count them again.
- **Cargo release:** Cargo 1.100's multi-package dry-run. It also observes crates.io, tags, and the GitHub Release without changing them.

`.github/scripts/plan-release-versions.sh <base>` prints the plan. It follows these rules:

- Each package's fragments pick its level from their kinds: `breaking` and `Removed` are major, `Added`, `Changed`, and `Deprecated` are minor, and `Fixed` and `Security` are patch. The highest level wins.
- Below 1.0.0, Cargo treats the minor version as the major one, so each level bumps one place lower.
- `zebrad`'s major version marks a network upgrade, so `zebrad` stops at a minor version unless one of its fragments has the `network-upgrade` kind.
- A prerelease version graduates to its release version.
- A path dependency that moves to an incompatible version raises a package to at least a patch release, so its new requirement is published. When the package's library sources outside `src/bin` name that dependency, it inherits the break, even if its own fragments plan a smaller change, because a public signature can expose the dependency's types without a `pub use`. `zebrad` has no library API, so it only gets the patch.

Before publication, a green report with `reason: "incomplete"` is expected: the plan and dry-run passed, while the planned crates, tags, or GitHub Release are correctly absent. The job summary shows the complete plan and observed state, so maintainers can review readiness without running local commands.

### What Happens After Merge

Merging the approved Release PR starts the post-merge release workflow. The controller uses the merge commit as the immutable release source and its first parent as the publication range base. Cargo Release publishes missing crates in dependency order, verifies that the published `zebrad` installs when it is part of the plan, then creates missing tags and the public `zebrad` GitHub Release. The release commit does not create another Release PR. That GitHub Release triggers the downstream workflows that publish signed Docker images, attach signed and checksummed Linux `x86_64` and `aarch64` binaries, and deploy long-lived GCP nodes.

No maintainer command is required when this workflow succeeds.

> [!IMPORTANT]
> Before the first release using this controller, a crates.io owner must confirm [Trusted Publishing](https://crates.io/docs/trusted-publishing) for every publishable workspace crate with repository `ZcashFoundation/zebra`, workflow `release.yml`, and environment `release`. Trusted Publisher bindings are visible only to crate owners, so repository CI cannot verify this prerequisite.

### If Release Readiness Fails

Open the failed job summary before retrying. Each failure identifies the next action:

| Failure | Next action |
| --- | --- |
| The Release PR is behind `main` | Wait for release-plz to update the PR. |
| A versioned changelog is missing or empty | For a direct package change, add the missing fragment on `main` with `changie new -j <project>`, then let release-plz refresh the PR. A dependency-only failure indicates a changelog batching regression; do not edit the generated branch. |
| A version differs from the fragment plan, or a manifest changes without a release | If a fragment's kind or project is wrong, fix it on `main` and let the Release workflow refresh the PR. Otherwise the workflow's apply step failed, and its log names the problem. After fixing it, freeze `main` in Merge Freeze, run `.github/scripts/plan-release-versions.sh <base> > releases.tsv` and `.github/scripts/apply-release-plan.sh <base> releases.tsv` on the Release PR branch, then commit and push the result (see [Review the Release PR](#review-the-release-pr)). |
| Cargo's dry-run fails | Fix the source or dependency problem on `main`. |
| Crate provenance, a tag target, or a release channel conflicts | Stop and ask a maintainer to investigate. |

Each new Release PR commit reruns the complete readiness check.

If no readiness run is available, first rerun the PR checks in GitHub. The manual dispatch below is the readiness exit hatch when the automatic PR check still does not start:

```sh
gh workflow run release.yml --ref main \
  -f operation=check \
  -f release_pr_number=<PR>
```

### If Publication Stops After Merge

Resume the same merged Release PR:

```sh
gh workflow run release.yml --ref main \
  -f operation=resume \
  -f release_pr_number=<PR>
```

`resume` reuses the same Release PR source, skips matching crates and tags, and continues from missing external state. It can repair configured mutable GitHub Release metadata, such as the release name, notes, draft state, or latest selection.

Do not retry immutable contradictions: a crate archive from another source commit, a tag that points to another commit, or a GitHub Release with a conflicting channel must stop for maintainer review. Do not manually repeat publication or overwrite external state.

If the automated workflow remains unavailable and a maintainer authorizes a break-glass manual release, follow the [manual release checklist](https://github.com/ZcashFoundation/zebra/blob/main/.github/PULL_REQUEST_TEMPLATE/release-checklist-legacy.md).

### Withdraw a Bad Release

Withdraw a release when it has a defect that operators must not install or keep running, such as a consensus failure, data corruption, a security vulnerability, or a sync regression that stalls nodes. Fix any other defect in a regular release. A maintainer makes the call, then works through these steps for each affected version. Steps 1 to 4 can run in any order; start with the step that limits harm fastest. Start step 5 as soon as a fix is ready; step 6 waits for the release it publishes.

In the commands, `<bad>` is the withdrawn version and `<good>` is the rollback target, both without the `v` prefix. `<good>` is the newest release that lacks the defect, has not reached its end-of-support height (see [Supported Releases](#supported-releases)), and supports every network upgrade that is active, or activates before the fix ships, on each network being rolled back. Compare the activation heights in `zebra-chain/src/parameters/constants.rs` at `v<good>` with the chain. A node on a release that lacks an active upgrade follows the old-rules chain, and the fixed release stops at startup on that state with "Cached state contains a legacy chain". If no release qualifies, do not point Latest, `latest`, or production at an older release; ship the fix.

1. Edit the GitHub Release. Put a warning block at the top of the notes that names the withdrawn versions and the version to install, if there is one, and keep the rest of the notes:

   ```sh
   gh release view v<bad> --json body --jq .body > notes.md
   # Add a "> [!WARNING]" block at the top of notes.md
   gh release edit v<bad> --notes-file notes.md
   ```

   If the withdrawn release is marked Latest, mark `v<good>` instead with `gh release edit v<good> --latest`. Delete the binaries so nobody installs them, after downloading any that the analysis needs:

   ```sh
   gh release view v<bad> --json assets --jq '.assets[].name' | xargs -I{} gh release delete-asset v<bad> {} --yes
   ```

   Keep the release and its git tag as the record of what shipped. Leave it a full release, not a pre-release or draft: `resume` treats a changed channel as a conflict. Do not run `resume` for the withdrawn version's Release PR, because it can restore the planned release notes and Latest selection.

2. Fix the Docker Hub tags. If `zfnd/zebra:latest` has the digest of the withdrawn image, point it at `<good>`. The copy keeps the image digest, so signatures and attestations still verify:

   ```sh
   docker buildx imagetools inspect --format '{{.Manifest.Digest}}' zfnd/zebra:latest
   docker buildx imagetools inspect --format '{{.Manifest.Digest}}' zfnd/zebra:<bad>
   docker buildx imagetools create -t zfnd/zebra:latest zfnd/zebra:<good>
   ```

   Run the `create` command only when the first two digests match, then check that `zfnd/zebra:latest` and `zfnd/zebra:<good>` print the same digest. In the Docker Hub repository, delete the `<bad>` tag and, if the withdrawn image has one, the `sha-<7 chars>` tag with the same digest (the short SHA of the Release PR's merge commit, which older releases were also tagged with), so nobody can fetch the withdrawn image by tag. A pull by digest can still succeed.

3. Roll production back to `<good>`. `zfnd-deploy-nodes-gcp.yml` builds and deploys the commit of the ref it runs from, so dispatch it from the good release tag, once per network and zone. Leave out a network whose active upgrades `<good>` does not support. The production state disks already exist, so skip the cached-disk lookup:

   ```sh
   for network in Mainnet Testnet; do
     for zone in us-east1-b us-east1-c us-east1-d; do
       gh workflow run zfnd-deploy-nodes-gcp.yml --ref v<good> \
         -f network="${network}" -f zone="${zone}" \
         -f environment=prod -f need_cached_disk=false
     done
   done
   ```

   A dispatch waits for the new template to roll out, not for node health, so check each MIG with the commands in [GCP Deployment Operations](gcp-deployment-operations.md#diagnose-a-stuck-mig), using `P=zfnd-prod-zebra` and the production MIG names, which use the lowercase network, such as `MIG=zebrad-mainnet-b`. If the withdrawn release changed the major `DATABASE_FORMAT_VERSION` in `zebra-state/src/constants.rs`, `<good>` cannot use the upgraded disks. The [rollback for that case](gcp-deployment-operations.md#db-format-version-break-release) deletes each disk and recreates it from its `-pre-major-<timestamp>` snapshot, so confirm the snapshots exist first; they exist only if that section's snapshot loop ran before the release.

4. Tell operators. The warning on the GitHub Release is the primary notice. If the defect is a vulnerability, publish a GitHub Security Advisory that names the affected and fixed versions, as described in [SECURITY.md](https://github.com/ZcashFoundation/zebra/blob/main/SECURITY.md#advisories-cves-and-credit).

5. Ship the fix through the normal process, with a change fragment (`changie new`) that names the withdrawn versions. Version numbers are never reused.

6. Yank the crate versions that carry the defect, only after step 5 has published the fixed versions. release-plz ignores yanked versions, so yanking the version that `main` still carries breaks the fix's Release PR. Always yank `zebrad`; yank a library crate only if its own code has the defect. The plan in the job summary of the release run's `Publish crates and GitHub Release` job lists every published crate version. Use a crates.io token limited to yanking (see [Zebra crates](crate-owners.md#logging-in-to-cratesio)):

   ```sh
   cargo yank zebrad@<bad>
   ```

   Existing `Cargo.lock` files keep working.

## Patch releases from a release branch

A patch release ships a published version plus a fix, and nothing else. It is built on a `release/X.Y` branch instead of `main`. [ADR 0009](https://github.com/ZcashFoundation/zebra/blob/main/docs/decisions/devops/0009-release-branches.md) records why.

> [!WARNING]
> The release pipeline does not support release branches yet ([#11433](https://github.com/ZcashFoundation/zebra/issues/11433)). Pull requests into `release/X.Y` do not run the required checks, so they cannot merge without an admin bypass, and the Release workflow does not open a Release PR there. Publishing a patch today is a break-glass manual release.
>
> A GitHub Release published from a release branch also moves Docker `latest` and deploys production on Mainnet and Testnet, even when a newer release is already out. If production must not run the patch, disable the `Deploy Nodes to GCP` workflow before you publish, and enable it again once the GitHub Release exists. If Docker `latest` must not point at the patch, move it back as in [Withdraw a Bad Release](#withdraw-a-bad-release), step 2.

### Create the release branch

Patch the line of the latest published stable release, whatever version an open Release PR on `main` proposes. If 6.4.2 is the latest stable release, that is `release/6.4`. Patching an older line takes an explicit maintainer decision.

Create the branch when the line first needs a patch, from the newest tag on that line:

```sh
git fetch origin --tags
git push origin 'v6.4.2^{commit}:refs/heads/release/6.4'
```

The `Release branches` ruleset protects every `release/**` branch: pull requests need the same review and checks as on `main`, and the branch cannot be deleted or force-pushed.

### Develop the fix

Open the fix pull request against `release/X.Y`. To reuse a fix that already merged to `main`, cherry-pick its merge commit. `-m 1` takes the whole merged change, and `-x` records where it came from:

```sh
git switch -c fix-<name>-6.4 origin/release/6.4
git cherry-pick -x -m 1 <merge commit of the main PR>
```

Add a change fragment with `changie new` unless the cherry-pick brought one. Never merge `main` into a release branch.

Just before publishing, set `ESTIMATED_RELEASE_HEIGHT` on the branch, as the [release issue template](https://github.com/ZcashFoundation/zebra/blob/main/.github/ISSUE_TEMPLATE/release.md) describes.

### Carry the fix into `main`

Every fix on a release branch must also reach `main`. Skip this when the fix was cherry-picked from `main`. Otherwise, open the forward-port pull request into `main` alongside the branch pull request, and track it in the patch's release issue until it merges.

### Retire the release branch

Delete `release/X.Y` only when maintainers explicitly end support for the line. A newer release or a renewed end-of-support height does not retire it.
