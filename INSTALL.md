# Install GoshCoder

The current preview has been built and exercised on Debian 13 x86-64 as a non-root user. Project verification requires Linux user namespaces, bubblewrap, a merged `/usr` installation and the selected project tools under `/usr`. ARM64 Linux and macOS have native build paths without current runtime certification. The project verifier is unavailable on macOS. Windows is unsupported.

## Build from source

Install Git, Bash, GNU Make, GCC, Python 3.13, curl, shasum, diff, grep and bubblewrap. On Debian the packages include `build-essential git python3 curl libdigest-sha-perl diffutils grep bubblewrap`. For CMake workers use CMake 3.22 or newer. Install [Foundation SDK 1.7.11](https://github.com/mirkobrombin/foundation-lang/releases/tag/v1.7.11) for your host. Verify the release checksum and put the extracted SDK's `bin` directory on PATH. Keep the rest of the SDK beside it.

```sh
foundationc --version
make build
./goshcoder doctor
./goshcoder version
```

Expect `foundationc 1.7.11` and `GoshCoder 0.1.0-dev`. A namespace error means your host cannot provide the required isolation. Use a supported host with user namespaces enabled.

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
