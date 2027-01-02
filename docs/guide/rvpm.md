# rvpm: the package manager

`rvpm` owns a Raven project: its manifest, dependencies, lock file, and
build. It drives the same compile pipeline as `raven build`, adding a
package context so `github.com/...` imports resolve through a shared
cache.

## Project layout

A package has an `rv.toml` manifest at its root. Its entry file decides
its kind: an application has `src/main.rv` (which defines `fun main()`)
and a library has `lib.rv` at the root (the file other projects import).

```
my_app/                  my_lib/
  rv.toml                  rv.toml
  rv.lock                  rv.lock
  .gitignore               .gitignore
  src/                     lib.rv         # the package API others import
    main.rv                lib_test.rv
    main_test.rv
```

`rvpm init` scaffolds an application; `rvpm init --lib` scaffolds a
library. Both also write a `.gitignore` that ignores the generated
`target/` directory, and a first test (`src/main_test.rv` or `lib_test.rv`)
that `rvpm test` runs. An application's binary is written to
`target/raven-out/<name>` (with a `.exe` extension on Windows); a library
has no `main`, so it is type-checked rather than compiled to a binary.

## Workspaces

A workspace groups several ordinary packages under one repository. The root
`rv.toml` may be virtual:

```toml
[workspace]
members = ["apps/api", "apps/worker", "tools/schema"]
default-member = "api"

[commands]
schema = { package = "schema", args = ["migrate"] }
```

Each member directory has its own `rv.toml`, `rv.lock`, dependencies, and
`target/` output. A root manifest may also contain `[package]`; that root
package is included automatically and must not appear in `members`. A virtual
root contains only `[workspace]` and optional `[commands]` sections.

Member paths are relative to the root and must remain inside it. rvpm rejects
missing manifests, duplicate paths, duplicate package names, symlink escapes,
unknown defaults, and commands that name unknown packages. When invoked from a
member or one of its nested directories, rvpm discovers the workspace by
walking upward and selects that member. At the root it selects
`default-member`, or the sole member when only one exists. Use `-p <name>` to
select explicitly.

`rvpm build --workspace` and `rvpm test --workspace` process every member.
`rvpm workspace list` prints the discovered packages and commands.

### Registered commands

A `[commands]` entry is structured data, not a shell command. Its `package`
must name an application member. rvpm builds that package through the normal
compiler and dependency pipeline, then executes it. `args` provides arguments
that are prepended to those supplied at invocation:

```bash
rvpm run schema up
# executes the schema package with: migrate up
```

The executable is stored in the member's normal `target/raven-out` directory.
rvpm records a fingerprint of local package files, dependency hashes, compiler,
and runtime. A later
command reuses the executable when those inputs are unchanged. Arguments and
the executable's exit code are forwarded unchanged. Use
`rvpm run -p api -- schema` when `schema` should be an ordinary argument to
`api` instead of a registered command.

## The rv.toml manifest

```toml
[package]
name = "demo"
version = "0.1.0"
authors = ["Ada", "Grace"]
edition = "v3"

[dependencies]
"github.com/martian56/raven-http" = "1.0"

[ffi]
sources = ["c/sqlite3.c"]
libs = ["m", "z"]
link_args = ["-L/opt/lib"]

[fmt]
indent_width = 4
wrap_width = 100

[build]
static = false

[dist]
targets = ["zip", "deb"]
description = "Demo application"

[[dist.assets]]
source = "assets"
dest = "assets"

[workspace]
members = ["tools/schema"]

[commands]
schema = { package = "schema", args = [] }
```

Sections:

- `[package]` (required): `name` and `version` are required. `authors`
  defaults to empty. `edition` defaults to `v3`, the only accepted value; a `v2` package is Raven 2 syntax and is rejected with a message saying so.
- `[dependencies]` (optional): keys identify a whole repository and must be
  bare `github.com/<user>/<repo>` paths. Values are git refs (a tag or branch).
  Source imports may add a subpath, but manifest keys may not.
- `[ffi]` (optional): native code linked into a program that uses the
  package. `sources` are bundled C files (relative to the package root)
  that `rvpm build` compiles and links in, `libs` are libraries to link
  (`-l[name]`), and `link_args` are raw linker arguments. The `[ffi]` of
  every dependency is collected, so a package can ship its own C (for
  example a bundled SQLite) and a consumer needs no system library
  preinstalled. Building bundled `sources` does need a **C compiler** on
  the machine doing the build (see below); pure-Raven packages with no
  `[ffi]` sources do not.
- `[fmt]` (optional): `indent_width` (default 4) and `wrap_width`
  (default 100) for the formatter.
- `[build]` (optional): `static = true` links a fully static Linux binary
  against musl, the same as `raven build --static` (see
  [Static Linux binaries](getting-started.md#static-linux-binaries)).
- `[dist]` (optional): package formats, output directory, application metadata,
  extra assets, Linux package dependencies, and Windows installer settings.
  See [Distributing applications](../specs/rvpm-dist.md) for the complete
  schema and required platform tools.
- `[workspace]` (optional): relative package member directories and an optional
  `default-member` package name. A manifest with this section is a workspace
  root.
- `[commands]` (optional): structured executable commands. Each entry selects a
  workspace application by package name and may provide default `args`.

Unknown fields are rejected so typos surface early.

### A C compiler for `[ffi]` sources

Compiling a package's bundled C `sources` (for example raven-sqlite's
`sqlite3.c`) needs a C compiler that matches the Raven build's ABI. On
**Windows** that is the MSVC toolchain: install the Visual Studio C++ Build
Tools, which rvpm then finds automatically, with no Developer Command Prompt
needed:

```text
winget install Microsoft.VisualStudio.2022.BuildTools --override "--quiet --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

A MinGW `gcc` will not work for the prebuilt Windows release: it emits GNU-ABI
objects that do not link into the MSVC-targeted build. On **Linux**, any `cc`,
`gcc`, or `clang` on `PATH` is used. Packages with no `[ffi]` sources need only
the system linker that every Raven build uses; the release does not ship one
(see [Getting started](getting-started.md#install)).

## Dependencies

A dependency is a `github.com/<user>/<repo>` path pinned to an explicit
git ref. In source, import it by its path:

```rust
import "github.com/martian56/raven-http" as http
from "github.com/martian56/raven-http" import get
```

A bare `github.com/<user>/<repo>` resolves to `lib.rv` at the package
root. A subpath such as `github.com/acme/greet/util/text` resolves to
`util/text.rv` within the package.

Only rvpm reads `rv.toml`, so build and run a file that imports a package
with `rvpm run` or `rvpm build`. `raven run`, `raven build` and
`raven check` compile one file on its own; on a package import they stop at
the import line and say so.

Version constraint ranges (semver) are future work. For now the
constraint string is treated as the literal git ref to fetch, so the
resolved version equals what you write. `rv.lock` records the commit each
ref named when it was locked, so a branch dependency stays pinned until you
run `rvpm update`.

## Commands

Every command that works on a package finds it the same way: inside a
workspace, the member that contains the current directory (or the one named
with `-p <name>`); otherwise the nearest `rv.toml` in the current directory
or a parent. So `rvpm add`, `install`, `build`, `doc`, and `fmt` behave the
same from `app/` and from `app/src/`. `rvpm help <command>` prints one
command's usage.

### rvpm init

```bash
rvpm init [name] [--lib]
```

Scaffolds a package in the current directory: `rv.toml`, a `.gitignore`,
an entry file and a test for it. By default that is an application
(`src/main.rv` and `src/main_test.rv`); with `--lib` it is a library (`lib.rv`
and `lib_test.rv` at the root). The test is written only along with a new
entry file. The name defaults to the
directory name. It will not overwrite an existing `rv.toml`, and it leaves
an existing `.gitignore` or entry file untouched.

### rvpm new

```bash
rvpm new <name> [--lib]
```

Like `init`, but scaffolds into a fresh `<name>/` directory instead of the
current one. The package name is the final path component. Use `--lib` for
a library.

### rvpm add

```bash
rvpm add github.com/<user>/<repo>[@<version>]
rvpm add <name>[@<version>]
```

Records the dependency in `rv.toml`, then resolves and writes `rv.lock`,
populating the cache. An existing entry is updated in place. Without
`@<version>`, rvpm asks the remote for its tags (`git ls-remote --tags`) and
records the newest semver release tag (a stable release wins over a
pre-release). If no such tag exists, or resolution fails for any reason,
neither `rv.toml` nor `rv.lock` is touched. The manifest edit preserves
comments and formatting.

A bare name is looked up in the [package index](libraries.md): `rvpm add
nest-orm` adds `github.com/martian56/nest-orm`, and the `raven-` prefix may be
left out (`rvpm add postgres`). A name the index does not have is an error
that suggests close matches.

The path must name a whole repository: `github.com/<user>/<repo>`. Import a
subpath from source instead. GitHub paths ignore case, so adding
`github.com/Acme/Lib` when `github.com/acme/lib` is already a dependency is
rejected; keep one spelling.

### rvpm search

```bash
rvpm search [words...]
```

Lists the packages in the [package index](libraries.md) whose name, tags or
description contain every word (case does not matter), best matches first.
With no words it lists them all. The index is compiled into rvpm; set
`RVPM_INDEX` to the path of another index file (the same TOML format as
`packages/index.toml`) to search that instead.

### rvpm remove

```bash
rvpm remove github.com/<user>/<repo>
```

Removes the dependency from `rv.toml` (the path is matched ignoring case) and
rewrites `rv.lock` without the packages nothing else needs.

### rvpm install

```bash
rvpm install [--locked]
```

Resolves `rv.toml` against `rv.lock` and fills the cache. rvpm walks the
dependency graph from `rv.toml` through the lock's pins. When every package
the graph needs is locked, each one is fetched and its tree re-hashed; a
hash mismatch aborts. Entries the graph no longer reaches (for example a
dependency you deleted from `rv.toml`) are removed from `rv.lock` and are
never fetched. When the lock is missing or incomplete, the graph is resolved
and `rv.lock` written, keeping the pinned commit of every entry that is
still wanted.

With `--locked`, `rv.lock` is never written: a missing lock, a lock that
does not cover `rv.toml`, or one with unused entries is an error. Use it in
CI. `build`, `run`, `test`, and `lock` accept `--locked` too.

### rvpm update

```bash
rvpm update [github.com/<user>/<repo>]
```

Re-resolves and rewrites `rv.lock`. With no path, every ref is resolved
again to the commit it names now, so a branch dependency moves to the
branch's current head. With a path, only that dependency's subgraph is
refreshed and every other entry keeps its pin. To bump a dependency, edit its
ref in `rv.toml`, then run `update`.

### rvpm fetch

```bash
rvpm fetch github.com/<user>/<repo>@<version>
```

Fetches one exact GitHub tag or branch into the shared cache and prints its
directory. This is a low-level cache operation; normal projects should use
`add` or `install`, which also maintain `rv.lock` and resolve transitive
dependencies.

### rvpm lock

```bash
rvpm lock [--locked]
```

Generates `rv.lock` when it is missing or does not hold the whole transitive
graph. If the lock is complete, the command verifies every package the graph
reaches against its recorded tree hash and drops entries nothing reaches.
`install` and `build` perform the same lock maintenance automatically; `lock`
is useful for explicit verification, and `rvpm lock --locked` only verifies.

### rvpm build

```bash
rvpm build [-p <package> | --workspace]
```

Ensures dependencies are installed and builds the package context from the
lock. For an application it compiles `src/main.rv` to
`target/raven-out/<name>` and reports the binary path. For a library it
type-checks `lib.rv` (and its modules) without producing a binary, so a
package author can verify the library compiles before publishing.

Inside a workspace, `-p` builds one named member and `--workspace` builds every
member. With neither option, the current, default, or sole member is selected.

On Windows, an `.ico` configured as `[dist.windows].icon` is also embedded
in the executable. MSVC builds use the Windows SDK resource compiler;
GNU builds use MinGW-w64 `windres`.

### rvpm dist

```bash
rvpm dist [--target <t1,t2>] [--out-dir <dir>]
```

Builds an application and packages it as one or more of `tar`, `zip`, `deb`,
`rpm`, `msi`, or `inno`. `--target` overrides `[dist].targets`, and
`--out-dir` overrides `[dist].out_dir`. Without configured targets, the host
default is `zip` on Windows and `tar` elsewhere. Libraries are rejected
because they do not produce an application binary.

Assets may be files or directories. Directories are copied recursively while
preserving nested files and empty directories. See
[Distributing applications](../specs/rvpm-dist.md) for manifest fields,
artifact names, and the external packaging tool required by each format.

### rvpm run

```bash
rvpm run [-p <package>] [command | program arguments]
```

Builds the application (the same path as `build`), then runs the produced
binary, forwarding any arguments after `run` and exiting with the
program's exit code. If the program crashes (a stack overflow, an access
violation, a signal), rvpm says so on stderr instead of exiting silently.
Fetch progress is printed only when something is downloaded, so it does not
surround the program's own output. A library has no executable, so `run` reports that
and exits non-zero; use `build` to type-check a library.

When the first argument matches a workspace `[commands]` entry, rvpm runs that
command's package instead. `-p` always selects a package directly and disables
registered-command matching.

### rvpm test

```bash
rvpm test [NAME] [--timeout <secs>] [--nocapture] [-p <package> | --workspace]
```

Discovers and runs the package's tests. With `NAME`, only the tests whose
name contains it run, so `rvpm test parse` runs `test_parse_empty`,
`test_parse_nested`, and so on. A test is a zero-argument function
named `test_*` in a `*_test.rv` file anywhere in the package (commonly
under `src/` or a `tests/` directory). It asserts with `std.test`; a failed
assertion panics, which the runner reports as a failure. A test may return a
`Result`, so that it can use `?`; it fails when it returns `Err`.

Inside a workspace, `-p` tests one named member and `--workspace` tests all
members, returning failure if any member fails.

<!-- check: skip -->

```rust
// src/math_test.rv
from std.test import assert_eq_int
from "./main" import add

fun test_add() {
    assert_eq_int(add(2, 3), 5)
}
```

Each test runs in its own process, so a panic from one failed assertion
fails only that test. A test that runs longer than `--timeout` seconds
(default 60) is stopped and fails. The command prints a per-test `ok`/`FAIL`
line with the reason (exit code, crash, or timeout), the output of each
failing test indented under it, and a summary, and exits non-zero if any
test fails. `--nocapture` also shows the output of passing tests. A test that
calls `std.test.skip(reason)` is listed as `skip` and does not fail the run. A
test file's `setup_each()` and `teardown_each()` functions, when present, run
before and after each of its tests.

```
running 2 tests
  ok   test_add
  FAIL test_add_wrong (exit code 101)
       | raven panic: assertion failed: 4 != 5
test result: FAILED. 1 passed; 1 failed
```

Test function names must be unique within a file. Libraries are supported:
a `*_test.rv` at the package root that imports `./lib` works without a
`src/main.rv`.

### rvpm workspace

```bash
rvpm workspace [list]
```

Discovers the workspace root from the current directory and lists its package
names, paths, and registered commands.

### rvpm fmt

```bash
rvpm fmt [--check | --write] [-p <package>] [paths...]
```

Formats Raven sources in place using the `[fmt]` settings from the package's
`rv.toml` (`--write` is accepted and is the default). With no paths it
formats every `.rv` file in the package (the build output and
hidden directories are skipped), so it works for both an application
(`src/main.rv`) and a library (`lib.rv` at the root). Pass explicit files
or directories to format only those, and `--check` to verify formatting
without writing (it lists unformatted files and exits non-zero).

### rvpm doc

```bash
rvpm doc [--html] [--open]
rvpm doc --std [--open]
```

Generates API documentation from the package sources into
`target/doc/<name>.md`. For each `.rv` file (excluding `*_test.rv`) it lists
the top-level `fun`, `class`, `enum`, `trait`, and constant `let` items with their
signatures and the `//` comment block written directly above each, and the
methods of each class, enum and trait the same way. Raven has
no separate doc-comment syntax, so any contiguous run of `//` lines above an
item is its documentation; an attribute line such as `@derive(...)` between
the comment and the item is skipped. Items whose name begins with `_` are
treated as internal and omitted.

```rust
// A semantic version, ordered by major then minor.
@derive(Ord)
class Version {
    major: int
    minor: int
}
```

documents `Version` with that comment as its description.

With `--html` it writes a static site instead: `target/doc/<name>/index.html`
lists the files, and each file gets a page with its items, a sidebar and a
filter box. The pages work offline and need no server. `--open` writes the
site and opens it in the default browser.

`rvpm doc --std` writes the same kind of site for the standard library, from
the sources compiled into rvpm, under `~/.rvpm/doc/std-<version>/` (next to
the package cache), so the stdlib reference is available offline. It works
outside a package.

### rvpm clean

```bash
rvpm clean                 # remove target/ of the current package
rvpm clean --doc           # remove only target/doc
rvpm clean --dry-run       # list what would be removed, and its size
rvpm clean --workspace     # clean the workspace root and every member
rvpm clean -p <package>    # clean one workspace member
```

Removes the package's `target` directory: compiled binaries, test binaries,
and generated docs. Sources, `rv.toml`, `rv.lock` and the shared package
cache are left alone (`rvpm cache clean` clears the cache). The next `build`,
`run` or `test` rebuilds what it needs.

### rvpm cache

```bash
rvpm cache dir                              # print the cache root
rvpm cache list                             # list cached packages
rvpm cache clean                            # remove the whole cache
rvpm cache clean github.com/<user>/<repo>   # remove one package's versions
rvpm cache clean github.com/<user>/<repo>@<version>   # remove one version
```

Inspects or clears the shared package cache. `clean` with no argument
removes the entire cache; with a `github.com/<user>/<repo>` argument it
removes every cached version of that one package, and with `@<version>` only
that version. Unknown options and extra arguments are rejected. The cache is repopulated
on the next `install` or `build`.

### rvpm version

```bash
rvpm version          # also: rvpm --version, rvpm -V
```

Prints the rvpm version.

### Errors

An invalid `rv.toml` or `rv.lock` is reported with its line and column.
`[package].version` must be a semantic version (`MAJOR.MINOR.PATCH`, with an
optional `-prerelease`, `+build`, or leading `v`). When two packages need
different versions of the same dependency, the error lists who requires
each version.

## The cache and rv.lock

Fetched dependencies live in a shared cache, one directory per resolved
version:

```
<cache_root>/github.com/<user>/<repo>@<version>~<commit>/
```

The cache root is `$RVPM_CACHE_DIR` if set, otherwise
`${HOME}/.rvpm/cache` (`%USERPROFILE%` on Windows). When rvpm resolves a
dependency it asks the remote which commit the ref names
(`git ls-remote`) and keys the cache entry on that commit, so a branch that
moves upstream lands in a new entry instead of reusing a stale one. A
populated entry is reused and never re-fetched. A new entry is downloaded as
a gzip tarball (a single HTTP GET, no history), falling back to git when that
is unavailable; either way the cache stores only working-tree content, and
symlinks in the fetched tree are removed. git runs without credential
prompts and without line-ending conversion, so a clone hashes the same as
the tarball. The dependencies of one install are fetched concurrently.
Commands that fetch print a line per package (downloaded or cached) and a
short summary. Use `rvpm cache list` to see what is cached and
`rvpm cache clean` to clear it.

Set `RVPM_OFFLINE=1` to keep rvpm off the network: dependencies are served
from the cache only, refs are not resolved to commits, and `add` without a
version fails.

`rv.lock` pins every transitive dependency by `(source, version)`, the
`commit` that version named when it was locked, and a SHA-256 tree content
hash, sorted deterministically so the file is stable across runs. The hash
normalizes path separators and ignores file modes and timestamps, so the
same tree hashes identically on Windows and Linux. Check `rv.lock` in next
to `rv.toml` for reproducible builds: a later install or build fetches the
pinned commits and verifies each tree still hashes to the recorded value.
Validation re-hashes every reached dependency on each install and build;
that is the integrity check, so there is no hash cache to trust.

A lock written by an older rvpm has no `commit` lines. It still loads; on
the next install each entry's ref is resolved to its commit, and when that
commit's tree matches the locked hash the commit is recorded. If the hash
does not match, the error says how to recover: `rvpm cache clean <pkg>` when
the cached copy is damaged, or `rvpm update <pkg>` when the upstream ref was
moved on purpose.

Everything in `rv.lock`, `rv.toml`, and command arguments is validated before
it reaches a path, a URL, or a git command line: user and repository names
use only `[A-Za-z0-9._-]`, refs follow `git check-ref-format` and may not
start with `-`, and commits are full hexadecimal SHAs. A dependency's
`[ffi].libs` and `[ffi].link_args` reach the linker, so each build names the
dependencies that add linker inputs.
