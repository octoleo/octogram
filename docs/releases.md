# Releasing OctoGram

The [CI workflow](../.github/workflows/ci.yml) builds and tests the Rust CLI,
REST API, TDLib integration, Ubuntu packages and standalone archives. Pull
requests run these checks without publishing.

## GitHub and VDM APT

Set the stable version in `Cargo.toml`, update `Cargo.lock` and merge both into
`main`. The workflow starts publication when the package version changes and
its `vX.Y.Z` tag is absent. A first commit adding the manifest also qualifies.

Configure the `vdm-packages` GitHub environment before the first release.

- Set the variable `VDM_PACKAGES_USER` to the Gitea publisher username.
- Store its package write token in the secret `VDM_PACKAGES_TOKEN`.
- The repository variable `VDM_PACKAGES_URL` defaults to
  `https://get.vastdevelopmentmethod.com`. Keep it at repository level so
  publication and the independent APT checks use the same server.

1. CI stages a GitHub draft for the tested commit. Each Ubuntu version has an
   amd64 Debian package, a standalone tarball and a SHA-256 manifest.
2. The publisher checks both package identities and manifests, uploads missing
   packages to the Noble and Resolute suites and compares public downloads
   byte for byte. A conflicting package stops publication.
3. Separate Ubuntu 24.04 and 26.04 runners install the
   [signed APT source](apt.md), verify the candidate and package digest, then
   exercise the installed CLI and TDLib before purging the package.
4. CI downloads the draft again, checks the digest of all six files, publishes
   the release and verifies the tag points to the tested commit.

VDM signs the APT repository metadata. The SHA-256 manifests on GitHub let you
verify the corresponding downloads. For example, run the following in the
directory containing both 24.04 downloads and their manifest.

```bash
sha256sum --check SHA256SUMS-ubuntu24.04
```

### Retry a release

Re-run the failed jobs on the original workflow run. If `main` still points
to that commit, you can also choose **Actions → CI → Run workflow**, select
`main` and enable **publish**. CI reuses the existing draft or release for
that exact commit, including the original build timestamps. It never replaces
published packages. If a draft upload stopped before all six assets arrived,
inspect the draft and registry before retrying. Use a new version for any
changed release bytes.

## Optional crates.io publication

Select **crates_io** when manually running CI on `main`. Select **publish**
as well to publish the GitHub and APT release first. The Cargo job requires a
published GitHub release with its tag on that exact commit. It checks the
registry for a name conflict or duplicate version and runs
`cargo publish --locked --dry-run` before uploading.

1. For the first publication, create a short-lived crates.io token allowed to
   publish a new crate. Store it in the GitHub environment `crates-io` as the
   secret `CARGO_REGISTRY_TOKEN`. Revoke and remove it after the first upload.
2. Set up [Trusted Publishing](https://crates.io/docs/trusted-publishing) on
   crates.io for the repository `octoleo/octogram`, workflow `ci.yml` and
   environment `crates-io`. Subsequent releases use the
   [Rust project's action](https://github.com/rust-lang/crates-io-auth-action)
   to exchange GitHub OIDC credentials for a short-lived registry token.

Cargo distributes the Rust source. Users installing through Cargo also need
[TDLib](tdlib.md). The Ubuntu packages and standalone archives include it.
