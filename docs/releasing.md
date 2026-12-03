# Releasing Seer

Versions are 0.x.y. To release, set the version in `Cargo.toml`, merge that change, and push a tag of the same version with a `v` in front, such as `v0.1.0`, on the merged commit. The release workflow (`.github/workflows/release.yml`) checks that the tag matches `Cargo.toml`, builds Seer, and publishes a GitHub release with `seer-<version>-x86_64-windows.zip`, which holds both programs, `LICENSE`, `README.md` and `docs`. The release notes are generated from the pull requests since the previous release.

## winget

Seer is not published to winget yet: its package identifier, `RKeelan.Seer`, is not in [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs). The release workflow's `winget` job uses [Komac](https://github.com/russellbanks/Komac) to open a pull request there for each release, copying the previous version's manifests. It needs:

- A classic personal access token with the `public_repo` scope, stored as the repository secret `WINGET_TOKEN`. Komac forks winget-pkgs to the token's owner and opens the pull request from that fork. Without the secret the job does nothing.
- A version of `RKeelan.Seer` already in winget-pkgs. The first must be submitted by hand, by opening a pull request with its manifests, which `komac new` can write and submit. It must be later than 0.1.0, whose `seer install` does not add the Installed apps entry, so winget could install it but not find it afterwards.

The manifests install the release zip as a zip with a nested `exe` installer: winget unpacks the zip and runs `seer.exe install`, so a winget installation is the same as one made by hand. Their `ProductCode` is `RKeelan.Seer`, the name of the entry `seer install` adds to Installed apps under `HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Uninstall`. Through that entry winget recognises the installation, reads its version and uninstalls it. Upgrading runs the new zip's `seer install` over the old installation, which works while the viewer is running.
