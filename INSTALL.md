# Install GoshCoder

GoshCoder 4.1.0 is a terminal application written in Foundation. Debian 13 on ARM64 and x86-64 is the primary target. Linux project verification requires user namespaces, bubblewrap, a merged `/usr` installation and the selected project tools under `/usr`. Project checks on macOS are experimental and read-only. See the [Windows x86-64 instructions](#windows-x86-64) for the portable ZIP.

## Install GoshCoder 4.1.0

The [terminal commands](README.md#install) fetch the [4.1.0 release](https://github.com/goshitsarch-eng/GoshCoder/releases/tag/v4.1.0). Both installers select the Foundation package for your platform and verify its SHA-256 digest before extraction. To review the scripts before running them, open [install.sh](https://github.com/goshitsarch-eng/GoshCoder/blob/main/install.sh) or [install.ps1](https://github.com/goshitsarch-eng/GoshCoder/blob/main/install.ps1) on GitHub. For a manual installation compare the download with the release's `SHA256SUMS` and extract the archive.

### Install or upgrade with curl

On Debian 13 and macOS, use the same command for a fresh install or an upgrade. Run it as your usual user with curl, tar, awk and either sha256sum or shasum available.

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh
goshcoder version
```

The installer checks the download and starts the new binary to verify its version. It stores each release in its own directory under `~/.local/share/goshcoder/`. On an upgrade it replaces the `~/.local/bin/goshcoder` link in one step. If verification fails, the old command still works. On a first install you may need `export PATH="$HOME/.local/bin:$PATH"` in your shell profile. The installer leaves shell startup files alone.

Finish a running mission with the version that created it. You can still run that version by its full path, printed during an upgrade. For example, on Linux ARM64 use `"$HOME/.local/share/goshcoder/goshcoder-4.0.0-debian13-arm64/goshcoder" version`. Keep older workspaces with their original binaries. For a new mission, start from committed HEAD.

**Keeping existing command?** The installer preserves regular files, unrelated links and newer versions. To put GoshCoder elsewhere, choose another directory and place it first on PATH. If you originally used `--dir`, use the same option again to upgrade that command.

```sh
curl -fsSL https://raw.githubusercontent.com/goshitsarch-eng/GoshCoder/main/install.sh | sh -s -- --dir "$HOME/.local/foundation-bin"
export PATH="$HOME/.local/foundation-bin:$PATH"
```

### Install with PowerShell

On Windows, run x64 PowerShell as your usual user. The script installs under `%LOCALAPPDATA%\Programs\GoshCoder\4.1.0` and adds that directory to the current session and user PATH. See the [Windows setup requirements](#windows-x86-64).

### Verify your installation

Run `goshcoder version` and expect `GoshCoder 4.1.0`. Use `goshcoder doctor` to check runtime dependencies. Linux shell checks need Git, bubblewrap and the project tools. The macOS packages target macOS 13 or later. They are experimental and have no Apple notarization.

## Build from source

On Linux, install Git, Bash, GNU Make, GCC, Python 3.13, curl, shasum, diff, grep, coreutils, CA certificates and bubblewrap. On Debian the packages include `build-essential git python3 curl libdigest-sha-perl diffutils grep coreutils ca-certificates bubblewrap`. For CMake workers use CMake 3.22 or newer. Install [Foundation SDK 1.7.11](https://github.com/mirkobrombin/foundation-lang/releases/tag/v1.7.11) for your host. Verify the release checksum and put the extracted SDK's `bin` directory on PATH. Keep the rest of the SDK beside it.

```sh
foundationc --version
make build
./goshcoder doctor
./goshcoder version
```

Expect `foundationc 1.7.11` and `GoshCoder 4.1.0`. A namespace error means your host cannot provide the required isolation. Use a supported host with user namespaces enabled.

## Windows x86-64

The portable ZIP contains a Windows executable, data, licenses and manuals. The 4.1.0 executable completed a two-model test mission, revision, verification, review and export under Wine with Git for Windows and curl. Native console editing, Ctrl+Break, NTFS durability, credential ACLs and WSL isolation require native qualification. Use a non-sensitive evaluation repository. No installer, services or elevation are required to unpack it.

Use a Windows 11 x64 installation on C with Git for Windows at `C:\Program Files\Git` and the system curl. Check the SHA-256 digest against the sidecar before extracting. From PowerShell in the extracted directory, run the following.

```powershell
$app = (Resolve-Path .\goshcoder.exe).Path
& $app version
& $app doctor
```

Use HTTP model routes on this platform. Installed client adapters and POSIX role scripts are unavailable. For a first mission start two local OpenAI-compatible engines. Replace the example names and ports with their real model IDs and ports. In a trusted checkout with a committed `settings.json`, choose a new path outside all worktrees. This example changes one numeric field.

```powershell
$work = "$env:LOCALAPPDATA\GoshCoder-example"
& $app mission $work HEAD 'Set retries to 3 and preserve other settings' '@json-field settings.json retries 3' '@openai-local planner 18202' '@openai-local worker 18201' settings.json
Set-Location $work
& $app doctor
& $app setup
& $app step
& $app plan
```

After inspecting the plan use `& $app authorize`, then `& $app run` and `& $app status --json`. Keep the workspace on a local NTFS drive in a directory private to your account. The program sets a protected inheritable user ACL on creation. External HTTP header files must be regular single-link files owned by the user with an ACL granting access only to that user. Do not store them within the checkout or workspace. Avoid synced directories and network shares.

**Verification options.** Content checks work without WSL on exact Git blobs. Use `@text notice.txt "Try three times.\n"` for the complete UTF-8 file, including the final newline. Use `@json-field settings.json retries 3` for a top-level JSON scalar. Keys use the same simple identifier rules as path segments. Values are compared by JSON serialization, so a string differs from a number. Both require an authorized file. These checks can also be used on Linux, as well as in final, confirmation or individual criteria gates.

Shell checks require Debian on WSL 2, the standard drive mounts under `/mnt`, user namespaces, bubblewrap and the selected tools inside Debian. Confirm the distribution and version with `wsl --list --verbose`. Inside Debian install `bubblewrap bash coreutils` and the project dependencies under `/usr`. Run `doctor` in the workspace to check the configured verifier. GoshCoder invokes `wsl.exe --distribution Debian --exec /usr/bin/bwrap` and copies the read-only checkout into a temporary Linux filesystem for each command. Setup refuses a missing backend. There is no host-shell fallback. Use a clean, trusted distribution. The operator controls it.

### Build or qualify the Windows archive

With Python 3, the pinned SDK (including runtime sources) and x86-64 MinGW-w64 on PATH run `python tools/windows_build.py --package`. On Linux use the POSIX thread variant of the cross-compiler and `make windows-package`. Override the compiler with `MINGW_CC`. The script stages a target-specific lock, checks the package, emits Windows C and links the SDK runtime statically. Artifacts go under `build/windows` and `build/packages`. No Python or compiler is needed for the installed controller.

On a Windows test host, extract the package into a fresh folder and run the following from a source checkout, substituting the installed path. Git must be on the test runner's PATH.

```powershell
python tests/windows.py --app $app
python tests/windows.py --app $app --wsl
```

The second test also requires Python 3 in WSL. The test server uses scripted local responses and no subscription. For a Linux compatibility check, prepare an isolated Wine prefix with the Windows Git and curl dependencies above. Run `python3 tests/windows.py --app build/windows/goshcoder.exe --wine /path/to/wine64 --drive /path/to/prefix/drive_c` in that prefix's environment. This checks CLI behavior only.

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
name=goshcoder-4.1.0-debian13-amd64
sha256sum -c "$name.tar.gz.sha256"
tar -xzf "$name.tar.gz"
./"$name"/goshcoder --help
```

Run the executable directly or copy it into a private directory on PATH. Keep its documentation and license files. The checksum checks archive integrity. It does not authenticate the publisher.

The installed program runs without the SDK or Python unless you select a check that needs them. Git, the platform sandbox, shell utilities and any configured clients must remain available. Preserve the whole workspace and binary together before changing versions. Journal compatibility across major versions is not guaranteed.

## Build a private Debian package

On Debian 13, install the build prerequisites above plus `dpkg-dev` and `binutils`. Run `make deb-package` on the target architecture. This checks two builds, extracts an unsigned package in a private directory and exercises the installed CLI without changing system packages. The resulting files are under `build/packages/`.

For example, to inspect and try the amd64 package as an ordinary user, run these commands from the source checkout.

```sh
cd build/packages
file=goshcoder_4.1.0_amd64.deb
sha256sum -c "$file.sha256"
dpkg-deb --info "$file"
prefix=$(mktemp -d)
dpkg-deb -x "$file" "$prefix"
"$prefix/usr/bin/goshcoder" doctor
```

The Debian layout places documentation in `/usr/share/doc/goshcoder` and data in `/usr/share/goshcoder`. The dependency list covers the local controller. HTTP routes need curl and the appropriate certificates. Verification tools and any installed model clients depend on the project and routes you choose.
