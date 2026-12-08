## What this changes



## Why



## How it was tested



## Checklist

- [ ] The title is a Conventional Commit: `type(scope): summary`, where the scope is optional and the type is one of `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `revert`. A change that breaks compatibility has `!` after the type or scope, for example `feat(server)!: rename the admin port option`. The title becomes the commit message when the pull request is squash-merged; this description does not.
- [ ] `cargo fmt --all --check` passes.
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes, with and without `--features poolgate/mock`.
- [ ] `cargo test --workspace` passes, with and without `--features poolgate/mock`.
- [ ] The documentation is updated if a command, an option, an environment variable or a behaviour changed.
- [ ] No device URL, key, token, password, real address or personal detail appears in the code, tests, logs or screenshots.
- [ ] If this changes anything under `.github/` (workflows, rulesets, templates), the description says what and why: a maintainer reviews those changes by hand, because the checks of this pull request run its own copy of the workflows.
