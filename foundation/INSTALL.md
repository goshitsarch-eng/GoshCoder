# Private development package

Use only a trusted local build on the platform named in the archive. These archives are unsigned and have no automatic updater. Keep the previous binary and a backup of your workspace. See [security limits](SECURITY-REVIEW.md).

1. In the build output directory run `shasum -a 256 -c NAME.tar.gz.sha256`, replacing NAME with the archive name. This checks file integrity. Verify the source independently.
2. Extract with `tar -xzf NAME.tar.gz` inside a new private directory. Run `./NAME/goshcoder --version` and `./NAME/goshcoder --help`.
3. Use the absolute executable path from a disposable bare repository with a direct local main branch, no checkout of main and no remotes. Run `goshcoder wizard` to configure a team or `goshcoder tui` to inspect an existing mission. See [configuration](CONFIGURATION.md).
4. To upgrade, stop the controller, stage the new executable separately and compare `status --json` on the same workspace. Check mission identity, event, head and evidence before continuing. No automatic journal conversion is provided.
5. To uninstall, close the application and remove only the extracted directory. Workspace policies, mission records and Git refs remain in the workspace.

The macOS ARM64 build requires sandbox-exec. The Debian 13 ARM64 build requires bubblewrap with unprivileged user namespaces. Both need Bash, Git, curl, diff and standard command-line utilities. Compiler verification also needs the pinned Foundation SDK.
