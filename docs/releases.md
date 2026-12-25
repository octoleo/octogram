# Releasing OctoGram

The [CI workflow](../.github/workflows/ci.yml) runs on pull requests and
pushes to `main`. To publish, merge a new stable `X.Y.Z` in `Cargo.toml`
with its updated `Cargo.lock`. Update the OpenAPI version, Compose image,
`.env.example`, README and installation examples together. Pin the previous
release image, archive URL and SHA-256 digest in
[`scripts/test-container.sh`](../scripts/test-container.sh) for the upgrade
test. Add the user-facing changes to the [release notes](changelog.md).
CI checks the OpenAPI version and both Compose defaults against Cargo.
It derives the image tags and package names from the same version.

Pull requests build and test without publishing. On `main`, an unchanged
version or existing tag produces a notice in the run summary. Do not create
the tag in advance. GitHub creates it when CI publishes the release.

## One-time configuration

- Set up [two dedicated Telegram accounts for LiveTest](live-test.md). For a
  private HTTPS download, set both `OCTOGRAM_LIVE_FILE_URL` and
  `OCTOGRAM_LIVE_KEY` as repository secrets. Run the test on `main` with only
  `live_test` selected to check the configuration without publishing.
- In the `vdm-packages` environment, set the variable `VDM_PACKAGES_USER`
  and secret `VDM_PACKAGES_TOKEN` for a Gitea user with package write access.
  The repository variable `VDM_PACKAGES_URL` defaults to
  `https://get.vastdevelopmentmethod.com`. Keep it at repository level for
  the independent APT checks. The `octoleo` Arch repository uses a separate
  [signing key](../.github/vdm-arch-fingerprint). To read its public fingerprint,
  run `bash scripts/publish-vdm-arch.sh --probe`. Confirm an unexpected change
  with the registry administrator before changing either pin.
- Set the Actions secret `CARGO_REGISTRY_TOKEN` at repository level or in
  the `crates-io` environment. The first publication requires permission to
  create the crate. For subsequent releases, either keep a suitably scoped
  token or configure [Trusted Publishing](https://crates.io/docs/trusted-publishing)
  for `octoleo/octogram`, workflow `ci.yml`, environment `crates-io`. Once
  configured, revoke and remove the bootstrap secret. Without the secret,
  an existing crate uses the [Rust project's OIDC action](https://github.com/rust-lang/crates-io-auth-action).
- Create a public [Docker Hub repository](https://hub.docker.com/r/octoleo/octogram).
  Set Actions secrets `DOCKERHUB_USERNAME` and `DOCKERHUB_TOKEN` at repository
  level or make the organization secrets available to this repository. The
  account needs push access to `octoleo/octogram`. The Docker Hub job receives
  these credentials only after the GitHub release is public.
- GitHub Actions needs permission to write releases and publish packages.
  The image publishing jobs request `packages: write`. GHCR uses the
  workflow's built-in token. Allow the repository to publish the package
  if organization policy restricts creation. For anonymous pulls, check
  **Packages → octogram → Package settings → Change visibility** after
  the first push. See [registry access](docker.md#registry-access).

## What a release verifies

1. Test Rust, the API and the publishers. Build the CLI and pinned TDLib on
   Ubuntu 24.04, Ubuntu 26.04 and Debian 13 amd64. Test every package and
   tarball. Build a pacman package from the verified Trixie binaries and
   a portable AppImage from Noble. Run both and check TDLib. Test local,
   HTTPS and two-profile imports with synthetic Telegram accounts.
2. Build a non-root Linux amd64 image from the tested Trixie package. Run
   `doctor` with the real TDLib, then use a local Telegram fixture to test
   Compose setup, health, authorized reads and revocation. Upgrade single-account
   and managed installations from the previous release. Verify databases,
   grants, webhooks, pending retries, media and a separate host bind mount.
   In **Packaged CLI and API**, LiveTest then runs the extracted Noble archive
   with two real Telegram accounts managed by one listener. This step must succeed before staging.
3. Stage 16 files in a GitHub draft at the tested commit. Each APT suite
   has a Debian package, standalone archive and SHA-256 manifest. Docker has
   a compressed image archive and its own manifest. Arch has a package,
   PKGBUILD and manifest. AppImage has an executable and manifest.
4. Publish missing packages to VDM and compare public downloads with the draft.
   Fresh Noble, Resolute and Trixie environments use the [signed APT source](apt.md), verify
   the candidate and digest, install the package, run the CLI and TDLib, and
   purge it. The Arch publisher probes the VDM registry, matches its public
   key against the reviewed fingerprint and verifies the signature and
   downloaded package bytes. If that registry is unavailable (404 or 410),
   the job reports GitHub as the Arch download source. A conflicting package
   stops publication.
5. Verify the draft, publish by release ID, then check the public tag,
   commit and all 16 downloads. On a transient error, read back GitHub's
   state before retrying the same draft.
6. Publish GHCR, Docker Hub and crates.io independently. Both image jobs load
   the same verified archive and compare the image ID, revision and version.
   Each publishes `X.Y.Z` and `vX.Y.Z` without overwriting a conflicting tag,
   then moves `latest` only for the current GitHub release. Authenticated and
   anonymous pulls must return the expected digest for each tag.
7. Cargo checks the GitHub tag and registry ownership metadata and runs
   `cargo publish --locked --dry-run` before a new upload. The job checks
   the public crate checksum, repository and source commit even on a retry.
   Cargo installations require a separate [TDLib installation](tdlib.md).

Verify downloads from a directory containing the files and corresponding
manifest. For example, to check both Noble downloads and the Docker image,
run the following.

```bash
sha256sum --check SHA256SUMS-ubuntu24.04
sha256sum --check SHA256SUMS-docker
```

## Resume a release

Use **Re-run failed jobs** on the original run. If `main` still points to
the release commit, you can also select **Actions → CI → Run workflow**,
choose `main` and enable **publish**. Select only **crates_io** to retry
Cargo alone for an existing GitHub release.

CI reuses the original release files, including their build timestamps.
If a draft upload stopped before all 16 files arrived, inspect the draft
and registry before retrying. Use a new version for changed release bytes.
