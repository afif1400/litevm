# Install the versioned local package

Use Apple Silicon macOS with APFS, Git and Python 3.11+. The installer uses the bundled filesystem formatter and checks the macOS signatures of the CLI and all three native helpers, including the bridge's hypervisor entitlement. The guest runs offline. The local package contains the qualified R1 build, its notices and the Python commands.

From this source tree, package a qualified build and save the printed SHA-256. The default qualification receipt is `release/evidence/build-b.json`. Use `--qualification FILE` for another independently verified build manifest.

```sh
python3 release/package.py --build "/path/to/qualified/build" --version alpha.1 --output "$HOME/litevm-alpha.1"
```

Copy the whole package to the destination Mac or directory. Use the trusted local installer and checksum from the builder. From any directory, install and run the quick start from the [README](../README.md#quick-start) in a Git checkout.

```sh
pkg="$HOME/litevm-alpha.1"
prefix="$HOME/.local"
python3 "$pkg/install.py" --prefix "$prefix" install "$pkg" --sha256 "$archive_sha256"
export PATH="$prefix/bin:$PATH"
command -v litevm
```

Set `archive_sha256` to the printed digest before running these commands. It covers `runtime.zip`, whose manifest pins the adjacent `rootfs.ext4`. Keep both files together. To shrink a package for download, replace the image with `rootfs.ext4.xz` (`xz -9 -T0 rootfs.ext4`). The installer unpacks it and checks the result against the same pin. Same-volume APFS clones save space during packaging, installation and seed creation. Cross-volume copies require space for the entire image.

| Path under the prefix | Contents and ownership |
| --- | --- |
| `bin/litevm` | Installer's symlink to the active compiled CLI. |
| `lib/litevm/versions/VERSION` | Installed executables, scripts, image, boot assets, notices, package inventory and prepared stock seed. Reserve this directory for runtime files. |
| `lib/litevm/.owner`, `lib/litevm/.transaction` | Installer ownership marker and private staging area. Retrying cleans interrupted staging. |
| `share/litevm/workspaces` | User-owned named disks, job history and saved work. `LITEVM_WORKSPACES` still overrides this path. |

Installation serializes changes to the prefix, verifies the payload, prepares a fresh stock seed with the native CLI and switches the command by atomic rename. Repeat the command to verify and reuse a version. Install a different version ID to upgrade. Running jobs and stopped workspaces retain their original boot files. Installing a previous package selects it again. A version ID always identifies the same payload. Reuse checks the recorded seed disks and machine configuration before switching. If a stock seed is damaged, finish running jobs, stop named workspaces, uninstall, and reinstall the required versions.

Machine records contain absolute boot paths and disk identities. Keep the prefix at the same path. Upgrades retain earlier versions so compatible saved disks can resume. After uninstall, reinstall each saved workspace's originating version at its original prefix, then select the desired active version. For checkout-created seeds or workspaces, keep their original boot files in place and use `--seed` or `LITEVM_WORKSPACES` as appropriate. Prepare a fresh seed for a new boot format. Keep older saved disks with their matching runtime until an explicit migration is available.

Stop running workspaces and finish disposable jobs before removing the runtime. Keep repositories, returned patches and custom seeds outside the installer-owned paths. Uninstall removes the recognized command and runtime files tracked by installation identity. It preserves the package, custom seeds, workspace store, repositories and patches. Repeat uninstall after an interruption. Unlisted files can stay inside a version directory across reinstall. If an unrelated file occupies a required name, move it aside before installing.

```sh
python3 "$pkg/install.py" --prefix "$prefix" uninstall
```

## Recover a legacy installation

Older packages recorded runtime hashes but no file identities or checksum for the prepared workspace. Use the **new** installer for uninstall. It preserves each legacy version directory in full, including its receipt, seed disks and any replacements. Installing a different version ID alongside it still works.

To reinstall the same version, finish jobs, stop named workspaces and run the uninstall command above. Move each reported legacy directory into a fresh backup directory outside the prefix. For example, if the reported version is `alpha.1` and the prefix is `$HOME/.local`, run:

```sh
backup=$(mktemp -d "$HOME/litevm-backup.XXXXXX") &&
  mv "$prefix/lib/litevm/versions/alpha.1" "$backup/"
```

If the receipt was missing or unreadable, move the reported unrecognized command aside too if it blocks installation. Leave the workspace store in place. Reinstall every saved workspace's originating package at its original prefix using the new installer and the package's trusted checksum. Select the desired active version last. Keep the backup until you have recovered any files or seed data you need.
