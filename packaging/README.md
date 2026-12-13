# Packaging

How the chordin binaries are built and how they reach Homebrew.

- `.github/workflows/release.yml` builds one binary per platform and, on a version tag,
  creates the GitHub Release.
- `homebrew/chordin.rb.in` is the template of the Homebrew formula, and
  `homebrew/render.sh` fills in the version and the checksums.
- The formula lives in [thash/homebrew-tap](https://github.com/thash/homebrew-tap) as
  `Formula/chordin.rb`, which is what `brew install thash/tap/chordin` reads.

| Platform | Target | Runner |
|---|---|---|
| macOS, Apple Silicon | `aarch64-apple-darwin` | `macos-latest` |
| Linux, x86_64 | `x86_64-unknown-linux-musl` | `ubuntu-latest` |
| Linux, arm64 | `aarch64-unknown-linux-musl` | `ubuntu-24.04-arm` |

The Linux binaries link musl statically, so one file runs on any distribution, with or
without Homebrew. There is no binary for Intel Macs or Windows.

## Releasing a version

1. Set `version` in `Cargo.toml`, run `cargo build` so that `Cargo.lock` follows, and
   commit both.
2. Tag the commit and push the tag:

   ```
   git tag v0.2.0
   git push origin v0.2.0
   ```

3. The workflow builds the three binaries and creates the release with the tarballs,
   `SHA256SUMS` and `chordin.rb`. It stops before building when the tag and `Cargo.toml`
   disagree.
4. The formula goes to the tap. With the `TAP_TOKEN` secret set, the workflow pushes it.
   Without it, copy it by hand, in a clone of thash/homebrew-tap:

   ```
   gh release download v0.2.0 --repo thash/chordin --pattern chordin.rb --dir Formula --clobber
   git add Formula/chordin.rb
   git commit -m "chordin 0.2.0"
   git push
   ```

`TAP_TOKEN` is a fine-grained personal access token for thash/homebrew-tap with the
repository permission "Contents: Read and write", stored under Settings > Secrets and
variables > Actions of this repository.

To try the build without releasing, run the workflow by hand (Actions > release > Run
workflow). It keeps the tarballs as workflow artifacts and publishes nothing.

## Why release assets and not workflow artifacts

`brew` and `curl` download without signing in to GitHub. A workflow artifact expires (90
days by default) and can only be downloaded by someone signed in with read access to the
repository. A release asset of a public repository stays and has a plain URL:
`/releases/download/<tag>/<file>`, or `/releases/latest/download/<file>` for the newest
release. The file names carry no version so that the second form keeps working.

- <https://docs.github.com/en/actions/how-tos/manage-workflow-runs/download-workflow-artifacts>
- <https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases>

The same holds for the repository itself: while it is private, its release assets need a
sign-in too, and `brew install` fails to download them.
