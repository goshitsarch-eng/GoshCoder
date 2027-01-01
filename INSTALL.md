# Install GoshCoder

The current preview has been built and exercised on Debian 13 x86-64 as a non-root user. Linux project verification requires user namespaces, bubblewrap, a merged `/usr` installation and the selected project tools under `/usr`. A Linux ARM64 cross-build passed version and help checks under QEMU. Native ARM64 and macOS execution remain unverified. The experimental macOS project verifier requires explicit opt-in and supports read-only checks. Windows is unsupported.

## Build from source

On Linux, install Git, Bash, GNU Make, GCC, Python 3.13, curl, shasum, diff, grep and bubblewrap. On Debian the packages include `build-essential git python3 curl libdigest-sha-perl diffutils grep bubblewrap`. For CMake workers use CMake 3.22 or newer. Install [Foundation SDK 1.7.11](https://github.com/mirkobrombin/foundation-lang/releases/tag/v1.7.11) for your host. Verify the release checksum and put the extracted SDK's `bin` directory on PATH. Keep the rest of the SDK beside it.

```sh
foundationc --version
make build
./goshcoder doctor
./goshcoder version
```

Expect `foundationc 1.7.11` and `GoshCoder 0.1.0-dev`. A namespace error means your host cannot provide the required isolation. Use a supported host with user namespaces enabled.

## Experimental macOS project checks

There is no native macOS test result for this build. Linux testing covered Foundation source checks and C generation for the macOS target, the generated profile text and the tree validator. Native compiler compatibility, Seatbelt enforcement, child cleanup and runtime behavior remain unverified on both Apple Silicon and Intel.

For evaluation on a disposable test Mac, install Xcode Command Line Tools, GNU Make, Python 3 and a matching native Foundation SDK. Confirm that `/usr/bin/sandbox-exec` is installed. This deprecated macOS utility may disappear or reject a profile on a different system version. Run the source build above and `python3 tests/apple.py -v` on the Mac. The native test requires a successful opt-in mission, rejects policy changes and checks that a fixture outside the checkout, an inherited descriptor and an environment marker stay unavailable. A skipped test does not demonstrate confinement.

Use a trusted, non-sensitive test project. Create a workspace with `mission` and select a read-only check such as `grep -qx 42 answer.txt`. In the new private workspace, explicitly enable the backend **before setup**.

```sh
printf '%s\n' experimental-v1 > policy/apple-project
goshcoder setup
```

Setup binds that exact file and the profile to the mission. It runs a local probe that must read a fixture, reject a write and deny reading an adjacent file. If the probe fails, stop. No unsandboxed fallback is available.

Each gate gets a fresh private checkout under `/private/tmp`. The sandbox profile permits reads of the checkout, system runtime and listed utilities. It grants no network access and permits writes only to `/dev/null` with output captured by the controller. The shell receives a fresh environment with `HOME` and `TMPDIR` set to the read-only checkout. Use Bash builtins or the system versions of `cat`, `sleep`, `grep`, `diff`, `wc`, `sort`, `tr`, `sed`, `awk`, `head` and `tail`. Checks that compile, create files or use installed developer tools require Linux.

The macOS verifier rejects symlinks, submodules, case-insensitive name collisions, Git-quoted paths (including non-ASCII names) and recursive Git tree listings above 1 MiB. External document attachments remain Linux-only.

## Install a private build

Run `make dev-package` to verify a local package and write an unsigned archive and SHA-256 sidecar under `build/packages/`. The following example uses Debian x86-64.

```sh
cd build/packages
name=goshcoder-0.1.0-dev-debian13-amd64
sha256sum -c "$name.tar.gz.sha256"
tar -xzf "$name.tar.gz"
./"$name"/goshcoder --help
```

Run the executable directly or copy it into a private directory on PATH. Keep its documentation and license files. The checksum checks archive integrity. It does not authenticate the publisher.

The installed program runs without the SDK or Python unless you select a check that needs them. Git, the platform sandbox, shell utilities and any configured clients must remain available. Preserve the whole workspace and binary together before changing versions. There is no guaranteed journal compatibility between development builds.

## Build a private Debian package

On Debian 13, install the build prerequisites above plus `dpkg-dev` and `binutils`. Run `make deb-package` on the target architecture. This checks two builds, extracts an unsigned package in a private directory and exercises the installed CLI without changing system packages. The resulting files are under `build/packages/`.

For example, to inspect and try the amd64 package as an ordinary user, run these commands from the source checkout.

```sh
cd build/packages
file=goshcoder_0.1.0~dev_amd64.deb
sha256sum -c "$file.sha256"
dpkg-deb --info "$file"
prefix=$(mktemp -d)
dpkg-deb -x "$file" "$prefix"
"$prefix/usr/bin/goshcoder" doctor
```

The Debian layout places documentation in `/usr/share/doc/goshcoder` and data in `/usr/share/goshcoder`. The dependency list covers the local controller. HTTP routes need curl and the appropriate certificates. Verification tools and any installed model clients depend on the project and routes you choose.
