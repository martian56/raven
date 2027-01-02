# Contributing to Raven

Thanks for your interest in contributing to Raven.

## Ways to contribute

- Report bugs and regressions
- Propose language or tooling improvements
- Improve documentation and examples
- Submit code fixes and new features

## Before you start

- Search existing issues and pull requests to avoid duplicates.
- For larger changes, open an issue first so we can align on scope and design.
- Issues labelled `good first issue` suit newcomers; `help wanted` ones need a
  bit more experience. To take one, comment on it so others know. You do not
  need to wait to be assigned.

## Development setup

1. Fork and clone the repository.
2. Install Rust (stable toolchain) and a C toolchain, which Raven uses to link
   programs: the MSVC Build Tools on Windows, gcc or clang on Linux.
3. Build:
   - `cargo build --workspace`
4. Run the checks CI runs:
   - `cargo fmt --check`
   - `cargo clippy --workspace --all-targets -- -D warnings`
   - `cargo test --workspace`

`cargo test test_name` runs a single test. After a change under
`raven-runtime/`, rebuild with `cargo build --workspace` before you run Raven
programs or tests, or they link against the old runtime. If you also run the
release build of `raven`, repeat the build with `--release`; the tests need the
debug one.

`cargo test --test golden` runs the programs in `examples/` and compares their
output with the committed `.rv.out` files. To refresh them after an intended
output change:

```bash
RAVEN_UPDATE_GOLDEN=1 cargo test --test golden
```

In PowerShell:

```powershell
$env:RAVEN_UPDATE_GOLDEN = "1"; cargo test --test golden; Remove-Item Env:RAVEN_UPDATE_GOLDEN
```

Then run `cargo test --test golden` once more without the variable, because the
refresh does not fail when an example stops compiling, and commit the result.

## Coding guidelines

- Keep changes focused and minimal.
- Follow existing style and naming conventions.
- Update docs/examples when language behavior changes.
- Add tests for bug fixes and new behavior when possible.

## Commit and pull request guidelines

- Use clear commit messages that explain intent.
- Reference related issues (for example: `Fixes #123`).
- Ensure CI passes before requesting review.
- Include a short summary and test plan in the PR description.

## Standard library changes

The modules are the `.rv` files under `stdlib/std/`. They are embedded in the
compiler, so there are no packaging or installer files to update.

If you change a module:

- Rebuild the compiler, since a built `raven` keeps the old sources.
- Add tests or an example that covers the change.
- Update its page under `docs/guide/stdlib/`.

If you add a module, also:

- Add a row to `BUNDLED_MODULES` in `src/resolve/stdlib.rs`.
- Add its name to `STDLIB_MODULES` in `src/resolve/imports.rs`.
- Add a page under `docs/guide/stdlib/` and list it in `mkdocs.yml`.

## Security issues

Please do not open public issues for security vulnerabilities.
See `SECURITY.md` for private reporting instructions.
