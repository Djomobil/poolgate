# Contributing to poolgate

Thank you for helping. This page explains how to build and test poolgate, how a change gets
merged, and how a release happens.

## Never post a secret

poolgate handles credentials. Before you open an issue, write a comment or push a commit,
check that none of the following is in it, including in logs, screenshots and pasted
configuration files:

- device keys and device URLs (anything that looks like `/d/0123456789.xxxxxxxx`);
- the admin token (`pga_...`), the `admin-token.txt` file a first start writes into the data
  folder, and the output of a first start on a terminal, which prints the token;
- OAuth codes, access or refresh tokens, and API keys (`sk-...`);
- `master.key`, `poolgate.db` or any copy of the data folder;
- a real `.env` file, Tailscale auth keys, Cloudflare tunnel tokens, private keys and certificates;
- the real address or host name of your server, if you do not want it public.

Replace such values with placeholders like `192.168.1.10`, `gateway.example.org` and
`/d/0123456789.REDACTED`. If you posted one by mistake, rotate it at once (create a new key or
run `poolgate admin-token`), then edit or delete the post.

A security problem is not reported in an issue: see [SECURITY.md](SECURITY.md).

## Building

You need:

- [rustup](https://rustup.rs): `rust-toolchain.toml` pins the Rust version (1.99.1) with
  rustfmt and clippy, and rustup installs it the first time you build in the repository;
- a C compiler, because `ring` and the bundled SQLite are compiled from C: `build-essential`
  (or your distribution's equivalent) on Linux, the Xcode command line tools on macOS, the
  Visual Studio Build Tools with the C++ workload on Windows.

```sh
cargo build -p poolgate              # debug build: target/debug/poolgate
cargo build --release -p poolgate    # release build: target/release/poolgate
```

The web UI is plain HTML, CSS and JavaScript in `crates/poolgate/ui`. There is no JavaScript
toolchain, no `npm install` and no bundler. Release builds embed the folder in the binary; debug
builds read it from disk, so after editing a UI file you only reload the page.

## The mock feature

The cargo feature `poolgate/mock` adds a fake upstream that answers like the real services,
so you can run the whole server without any subscription:

```sh
cargo run -p poolgate --features mock -- serve --mock
```

It keeps its data in `./data-mock`. poolgate has no demo mode: the mock is a development tool.

To work on the web UI with something on every screen, start the server as above, then fill it
with fake accounts, device keys and a few hundred requests:

```sh
pwsh scripts/dev-mock.ps1 -AdminToken <the token printed at start>
```

The script (PowerShell 7) starts nothing itself. It talks to the admin API, the device
listener and the mock's control routes on their default addresses (`-AdminUrl`, `-DataUrl`
and `-MockUrl` change them), refuses to run if the mock does not answer, and can be run again
on the same data. When the server's output is not a terminal, the first token is in
`data-mock/admin-token.txt` rather than on screen.

The feature exists only for tests and development. Release binaries and the container image
are built without it; never enable it in a build meant for real use.

## Checks

Pull requests run these checks, and they must pass before a merge. Run them locally first:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --locked --features poolgate/mock -- -D warnings
cargo test --workspace --locked
cargo test --workspace --locked --features poolgate/mock
```

`--locked` makes cargo fail if `Cargo.lock` is out of date: if you change a dependency, commit
the updated `Cargo.lock` with it.

The checks also run [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) with the rules in
`deny.toml`: every dependency must have an accepted licence and no known security advisory. If
you add or update a dependency and have cargo-deny installed, run `cargo deny --locked check`.
The checks run on Linux, Windows and macOS.

Add or update tests with your change. A bug fix comes with a test that fails without the fix.

## Pull requests

Nobody pushes to `main`, maintainers included. Every change arrives through a pull request:

1. Fork the repository (or create a branch if you have write access) and make your change.
2. Open a pull request against `main`. Describe what changes for a user, and why.
3. Wait for the checks to pass and for a review. Push more commits to the same branch to
   answer review comments; there is no need to rewrite history.
4. A maintainer merges with **squash merge**: the whole pull request becomes one commit on
   `main`, and **the pull request title becomes its commit message**.

### Pull request titles: Conventional Commits

Because the title becomes the commit message, the title is what is checked. It must follow
[Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/):

```
<type>[optional scope][!]: <description>
```

- `type` is one of: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`,
  `chore`, `revert`.
- `scope` is optional and names the part touched, in parentheses: `(ui)`, `(setup)`,
  `(store)`, `(docker)`.
- `!` before the colon marks a breaking change: something that worked before stops working,
  or needs a user to change a setting, a command or a file.
- By convention, the description is in English, in the imperative, starts with a lower-case
  letter and has no full stop at the end.

Good titles:

```
feat(ui): show the last request time of each device key
fix: keep a stream open when the upstream sends an empty event
perf(store): cache key hashes in memory
docs(deploy): explain how to back up the master key
fix(deps): update rusqlite to 0.43
ci: run the tests on macOS
feat(setup)!: write the device key into a header instead of the URL
```

Titles the check refuses: `Update README`, `fix bug`, `WIP`, `feature: add stuff` (not an
allowed type).

The release notes and the next version number are computed from these titles, which is why
the type and the `!` matter: a new feature, a fix and a breaking change each move the version
differently.

## Releases

Releases are made when the maintainer decides. Apart from the very first one, nobody creates
a tag by hand:

1. After each merge to `main` that brings a `feat`, a `fix`, a `perf`, a `revert` or a
   breaking change, an automated release pull request is opened or updated. It bumps the
   single workspace version in `Cargo.toml` (and `Cargo.lock`), adds the new entries to
   `CHANGELOG.md`, and also builds the release binaries for every platform as a check.
2. When the maintainer squash-merges that pull request, the release workflow tags the commit
   (`vX.Y.Z`), creates the GitHub release as a draft, builds the binaries, publishes them
   with the container image `ghcr.io/djomobil/poolgate`, and only then makes the release
   public. If a build fails, the release stays a draft until the failed jobs are re-run.

Do not edit the version in `Cargo.toml` or the `CHANGELOG.md` by hand in a regular pull
request.

### Notes for maintainers

- The release pull request is opened with the `RELEASE_PLEASE_TOKEN` secret (a fine-grained
  personal access token for this repository with Contents, Pull requests and Issues set to
  read and write), so its checks start by themselves. Without that secret, its checks wait
  after every update until you click **Approve workflows to run** in the pull request; closing
  and reopening the pull request also starts them.
- A failed release is finished with **Re-run failed jobs** on its run, or with **Actions >
  release > Run workflow** and the tag. Either way the draft becomes public only when every
  asset and the image are there.
- The first release, `v0.1.0`, has no release pull request: the tag is pushed together with
  the first commit (`git push --atomic origin main v0.1.0`), and the release workflow is then
  run by hand with tag `v0.1.0`.
- GitHub creates a new container package as private. As soon as the image job of the first
  release has pushed `ghcr.io/djomobil/poolgate`, open the package (your profile >
  **Packages** > **poolgate** > **Package settings**), set its visibility to **Public** and
  check that it is linked to this repository: until then `docker compose pull` fails for
  everybody else.
- Pull requests from forks run their own copy of the workflow files, so a change under
  `.github/` can make its own checks pass. Read such changes line by line before approving
  the workflow runs and before merging.
- `scripts/github-setup.sh` applies the repository settings this workflow relies on, with the
  GitHub CLI (`gh`) logged in as an administrator of the repository: squash merge only, the
  ruleset of `.github/rulesets/main.json`, read-only workflow token, approval of outside
  contributors' workflow runs, private vulnerability reporting and Dependabot alerts. Run
  `sh scripts/github-setup.sh --dry-run OWNER/REPO` first to see the changes. It is run once
  after creating the repository and once more after the first push, as its header explains.
- To move to a newer Rust, change `channel` in `rust-toolchain.toml`, `rust-version` in
  `Cargo.toml` and the `rust:` image of `Dockerfile` together.

## Licence of contributions

poolgate is distributed under the terms of both the MIT licence and the Apache License,
Version 2.0, at the user's choice ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in poolgate by you, as defined in the Apache-2.0 licence, shall be dual licensed as above,
without any additional terms or conditions.
