# Windows releases

The in-app updater follows stable releases from `Ladan444/low-multi-space`. It accepts a `vX.Y.Z` tag newer than the running version and an uploaded asset named `low-multi-space-windows-x86_64.exe`. The installed executable is a portable x86-64 MSVC build; no administrator privileges are requested.

1. Update `[workspace.package].version` in `Cargo.toml`, run `cargo check --workspace` and `cargo test --workspace`, commit the updated lockfile, and push the release commit.
2. On Windows x64 with the MSVC toolchain, build the pushed commit with `cargo build --locked --release -p lms-app`. Copy `target/release/low-multi-space.exe` to `low-multi-space-windows-x86_64.exe` in a staging directory.
3. Publish the staged `.exe` as a GitHub Release pointing at the pushed commit. The tag must match the workspace version, and the release must not be marked as a prerelease. Example:

   ```powershell
   $commit = (git rev-parse HEAD).Trim()
   gh release create v0.1.1 .\low-multi-space-windows-x86_64.exe `
     --repo Ladan444/low-multi-space --target $commit --latest --generate-notes
   gh api repos/Ladan444/low-multi-space/releases/latest --jq '.assets[] | {name,size,digest}'
   Get-FileHash .\low-multi-space-windows-x86_64.exe -Algorithm SHA256
   ```

   Verify the published asset size and GitHub's SHA-256 digest against the staged file. If anything needs correcting after publication, issue a new version rather than replacing the binary under the old tag.
4. Test updating a previous portable build in a writable directory using a disposable vault. After installation, close and reopen the app and confirm the new version under **Обновления**. On a first release with no earlier updater-enabled build, install the portable `.exe` manually.

The updater trusts GitHub Releases and normal platform TLS validation. The digest checks the exact bytes served by the release; it is not an independent code-signing signature. Downloads are verified before the current `.exe` is moved. The previous executable is kept alongside it as `<original name>.previous`; if necessary, close all instances and restore that file to the original `.exe` name.
