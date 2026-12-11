# Packaging

Drafts for distributing chordin through Homebrew. Nothing in this directory is active:
the workflow only runs once it is moved to `.github/workflows/`.

## What is here

- `release.yml`: GitHub Actions workflow. On a `v*` tag it builds chordin for Apple
  Silicon and Intel on one arm64 macOS runner, joins the two into a universal binary and
  creates a GitHub Release with the tarball, `SHA256SUMS` and a ready `chordin.rb`.
- `homebrew/chordin.rb.in`: the formula template the workflow fills in. The formula
  downloads the tarball from the Release and installs the binary, so installing needs no
  Rust toolchain.

## How a release would go

1. Move `release.yml` to `.github/workflows/release.yml`.
2. Set the version in `Cargo.toml`, commit, tag `v<version>`, push the tag.
3. The workflow creates the Release. Copy its `chordin.rb` asset into the tap repository
   as `Formula/chordin.rb`.

With a tap repository named `<user>/homebrew-tap`, installing is one command:

```
brew install <user>/tap/chordin
```

Homebrew clones the tap on the first install, and naming the formula in full
(`user/tap/formula`) is what marks it as trusted
([Tap Trust](https://docs.brew.sh/Tap-Trust)).

The formula can also live in this repository under `Formula/`, with no second repository.
Installing then takes the two-argument form of `brew tap`, which accepts any Git URL
([Taps](https://docs.brew.sh/Taps)):

```
brew tap <user>/chordin https://github.com/<user>/chordin
brew install <user>/chordin/chordin
```

## Why release assets and not workflow artifacts

A workflow artifact expires (90 days by default) and can only be downloaded by someone
signed in to GitHub with read access to the repository, so `brew` cannot fetch it. A
release asset of a public repository stays and has a plain URL
(`/releases/download/<tag>/<file>`) that needs no sign-in.

- <https://docs.github.com/en/actions/how-tos/manage-workflow-runs/download-workflow-artifacts>
- <https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases>

## What was checked, and what was not

Checked on an arm64 Mac (Homebrew 7.0.20, Rust 1.100.1), with the tarball served from a
`file://` URL and the tap cloned from a local Git repository:

- the build and packaging commands of the workflow, run by hand: both targets build, the
  universal binary runs
- the formula rendered from the template: `brew install`, `brew test`, `brew style` and
  `brew audit --strict` pass

Not checked, because the repository is private and has no release:

- the workflow itself on a GitHub runner (tool versions on the runner, `gh release create`)
- downloading the tarball from the real Release URL
- the Intel half of the binary on an Intel Mac

## Notes

- Build releases in CI. A binary built on a laptop carries the builder's home directory
  in its panic messages (`/Users/<name>/.cargo/registry/...`).
- Homebrew treats Intel Macs as unsupported (Tier 3) and plans to stop running on them in
  or after September 2027 ([Support Tiers](https://docs.brew.sh/Support-Tiers)). The
  Intel half costs one extra `cargo build`, so it is kept for now.
- Linux is not covered: the formula says `depends_on :macos`. Building from source with
  `cargo install --git` works there.
