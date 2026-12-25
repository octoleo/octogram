# Build OctoGram with TDLib on Linux

The APT and Arch packages, AppImage and standalone archives include the native library. Use
this guide for source builds and Cargo installations. OctoGram loads
`libtdjson.so` at runtime, so building the Rust binary alone does not install
Telegram support.

## Build the native library

From an OctoGram checkout on Debian 13, Ubuntu 24.04 or Ubuntu 26.04, install the build
dependencies and compile the JSON target as an ordinary user.

```bash
sudo apt-get update
sudo apt-get install -y build-essential ca-certificates clang cmake git gperf libssl-dev ninja-build zlib1g-dev
OCTOGRAM_TDLIB="$(bash scripts/build-tdlib.sh)"
export OCTOGRAM_TDLIB
```

The script checks out [TDLib 1.8.72](https://github.com/tdlib/td/tree/ba53e6aefe05047ca11c476bfad519c5d580e7d5)
at a fixed commit. It prints the absolute library path on stdout and sends
build output to stderr. Further runs reuse the library in
`~/.local/lib/octogram/<commit>/`. Set `CMAKE_BUILD_PARALLEL_LEVEL=1` in
memory-constrained environments. The default is two parallel jobs.

## Verify the installation

With a current stable Rust toolchain, run the following from the same shell.

```bash
cargo install --path . --locked
octogram doctor
OCTOGRAM_EXPECT_TDLIB_VERSION=1.8.72 cargo test --locked native_tdlib -- --ignored
```

The doctor command asks TDLib for its version and closes the client. The
native test repeats that cycle and checks the version. Neither needs a
Telegram account. Keep `OCTOGRAM_TDLIB` set to the printed absolute path for
future launches. Alternatively, keep a private copy next to Cargo's installation
so OctoGram finds it automatically after a new login.

```bash
install -Dm755 "$OCTOGRAM_TDLIB" "${CARGO_HOME:-$HOME/.cargo}/lib/octogram/libtdjson.so"
unset OCTOGRAM_TDLIB
octogram doctor
```

Repeat the copy when the pinned revision changes. For a systemd user service,
you can also set the absolute library path in the service environment.

The explicit library path takes precedence over a bundled library.
Use only a trusted library. If you switch to a prebuilt release, unset
`OCTOGRAM_TDLIB` to use its bundled copy. A distribution library may have
the same C entry points but a different [Telegram JSON schema](https://github.com/tdlib/td/blob/ba53e6aefe05047ca11c476bfad519c5d580e7d5/td/generate/scheme/td_api.tl).

## Build release files locally

On an Ubuntu amd64 builder, set `release` to the local Ubuntu version. Build
each suite on its corresponding system.

```bash
source /etc/os-release
release="$VERSION_ID"
cargo build --release --locked
bash scripts/package.sh "$release"
(cd dist && sha256sum -c "SHA256SUMS-ubuntu$release")
```

The package script stages the binary, TDLib, licenses, and documentation.
The Debian package also installs the systemd user unit.

On a disposable Ubuntu instance with the same suite, copy `dist/` and
`scripts/` into a common directory, then run the package check from there.

```bash
source /etc/os-release
sudo apt-get update
sudo bash scripts/test-package.sh "$VERSION_ID"
```

This installs the Debian package through APT, verifies that TDLib initializes
a fresh database and refuses unauthenticated startup, runs the token checks,
purges the package, then tests the standalone archive. It refuses
to replace an existing OctoGram installation.

## Update the bridge catalog

The checked-in `src/tdlib.schema` contains TDLib declarations under the
[Boost Software License](../LICENSE_1_0.txt).
Each line has one OctoGram policy followed by a native declaration.
`bash scripts/check-schema.sh` regenerates the declaration list from
the revision in the build script and compares the two. For offline use
supply the path to a clean `td/generate/scheme/td_api.tl` as the argument.
When updating TDLib, inspect changed arguments, nested constructors, outputs
and permissions. Assign a policy to every new declaration. Review the tests
that assert the release counts. A new function cannot be published merely
by upgrading the runtime library.

The pinned version defines 1,139 functions and 205 update constructors.
The bridge admits 559 client and four creation methods to argument validation.
140 update types qualify for projected account events. Other policies cover
device operations, administration of credentials, paid operations, tests,
bot operations and private events. Some operations have dedicated scoped
REST or CLI interfaces. Use `octogram capabilities` for the complete mapping.
