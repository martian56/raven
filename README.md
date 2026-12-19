<p align="center">
  <img src="./images/raven.png" alt="Raven Logo" width="260" />
</p>

<p align="center">
  A modern programming language built with Rust.<br/>
  Fast, safe, expressive, and easy to read.
</p>

<p align="center">
  <a href="https://github.com/martian56/raven/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/martian56/raven/ci.yml?branch=main&label=CI&style=for-the-badge" alt="CI Status"></a>
  <a href="https://github.com/martian56/raven/releases"><img src="https://img.shields.io/github/v/release/martian56/raven?style=for-the-badge" alt="Latest Release"></a>
  <a href="https://github.com/martian56/raven/blob/main/LICENSE"><img src="https://img.shields.io/github/license/martian56/raven?style=for-the-badge" alt="License"></a>
  <a href="https://marketplace.visualstudio.com/items?itemName=martian56.raven-language"><img src="https://img.shields.io/visual-studio-marketplace/v/martian56.raven-language?style=for-the-badge&label=VS%20Code" alt="VS Code Extension"></a>
</p>

<p align="center">
  <a href="https://martian56.github.io/raven/">Documentation</a>
  &middot;
  <a href="https://raven.ufazien.com/">Website</a>
  &middot;
  <a href="https://github.com/martian56/raven/releases">Releases</a>
  &middot;
  <a href="https://github.com/martian56/raven/issues">Issues</a>
</p>

## Why Raven

- Reads like Python with braces: classes, tuples, comprehensions, `x in xs`, f-string formatting, `len`/`sorted`/`enumerate` and the other builtins, named and default arguments, `x => x * 2` lambdas, inferred types.
- Runs at native speed: compiled through Cranelift into a native executable. On the benchmarks below it is ahead of Go on five of nine, ahead of C and Rust and level with Go on allocation-heavy code, and level with C on spectral norm; C and Rust stay ahead on tight integer and float loops.
- Compiles fast: a 10,000-line program builds in about 0.77 seconds, roughly four times faster than `go build` on the same program.
- Static typing with generics, traits, and sum types checked by an exhaustive `match`.
- A tracing garbage collector and `Result`/`Option` instead of `null`.
- Goroutines and channels that run in parallel across CPU cores (an M:N scheduler over a multi-threaded collector), with mutexes, wait groups, and `select`, and a C FFI for native libraries.
- A package manager (`rvpm`), one canonical formatter, and a VS Code extension.

## Quick Example

```rust
class User {
    name: str
    age: int
}

fun main() {
    let users = [User("ada", 36), User("alan", 41), User("grace", 85)]
    let names = [u.name for u in users if u.age > 40]
    let ages = {u.name: u.age for u in users}
    for (i, name) in enumerate(sorted(names)) {
        print("${i + 1}. ${name:<6} ${ages[name]:>3}")
    }
}
```

## Performance

Best of 7 runs in milliseconds, Raven 3.19.0 on a GitHub Actions
`ubuntu-latest` runner (4 vCPUs). Times are for the whole process, startup
included. The [`benchmarks`](.github/workflows/benchmarks.yml) workflow runs
[`benchmarks/runtime`](benchmarks/runtime) on Linux and Windows for every
release; its job summary has the full tables, including Python and the
programs without C or Rust versions.

| Benchmark | Raven | C (clang -O2) | Go | Rust (opt-level 3) |
|-----------|------:|------:|---:|-----:|
| fib(35), recursion | 41 | 26 | 47 | 28 |
| 1M dict inserts and lookups | 50 | 39 | 140 | 117 |
| 20M sieve | 114 | 97 | 132 | 96 |
| 200k string build | 16 | 14 | 32 | 15 |
| binary trees, allocation | 107 | 133 | 106 | 184 |
| mandelbrot 1600x1600, float loop | 185 | 155 | 156 | 155 |
| spectral norm, n = 2000 | 191 | 188 | 189 | 188 |
| fannkuch(10), list permutations | 217 | 184 | 196 | 177 |
| n-body, float math | 298 | 232 | 386 | 197 |

The [`benchmarks/compile-time`](benchmarks/compile-time) corpus (10,000 lines:
a main file and 62 modules) builds in about 0.77 s with Raven against 3.3 s for
`go build` on a Windows laptop.

## Install

Download the installer or archive for your platform from the [releases page](https://github.com/martian56/raven/releases):

- Linux: `.deb`, `.rpm`, or `.tar.gz`
- Windows: `.msi` or `.zip`

This installs the `raven` compiler and the `rvpm` package manager and adds them to your `PATH`. Compiling a program also needs a C linker on your machine (the MSVC build tools on Windows, `cc`/`clang` on Linux). A compiled program runs without Raven installed; on Windows it needs the Visual C++ runtime (`vcruntime140.dll`), and on Linux it links glibc dynamically.

A Docker image with the toolchain and a C linker is published for every release, as `ghcr.io/martian56/raven:<version>` and `:latest`. Build in it and copy the binary into a small runtime image:

```dockerfile
FROM ghcr.io/martian56/raven:3.8 AS build
COPY . /app
RUN rvpm build

FROM debian:bookworm-slim
COPY --from=build /app/target/raven-out/myapp /usr/local/bin/myapp
CMD ["myapp"]
```

In GitHub Actions, [`martian56/setup-raven`](https://github.com/martian56/setup-raven) installs Raven on the runner.

## Quick Start

```bash
# Compile and run a source file (short for `raven run hello.rv`)
raven hello.rv

# Compile a source file to a native binary
raven build hello.rv -o hello
./hello
```

Run `raven` with no arguments to try code interactively:

```text
$ raven
>>> let xs = [3, 1, 2]
>>> sorted(xs)
[1, 2, 3]
>>> fun double(n: int) -> int {
...     return n * 2
... }
>>> double(len(xs))
6
```

See the [REPL guide](https://martian56.github.io/raven/guide/repl/).

Project workflow with `rvpm`:

```bash
rvpm new my_app
cd my_app
rvpm run          # builds and runs src/main.rv
rvpm fmt          # format the .rv sources
rvpm test         # run test_* functions in *_test.rv files
rvpm dist         # package the application for distribution
```

rvpm also supports multi-package workspaces, explicit package selection, and
manifest-defined compiled commands. See the [rvpm guide](https://martian56.github.io/raven/guide/rvpm/#workspaces).

### Build from source

For contributors, or to track the latest commit:

```bash
git clone https://github.com/martian56/raven.git
cd raven
cargo build --release
```

The `raven` and `rvpm` binaries land in `target/release/`.

## Learn More

- Full docs: [https://martian56.github.io/raven/](https://martian56.github.io/raven/)
- Project website: [https://raven.ufazien.com/](https://raven.ufazien.com/)
- Getting started: [https://martian56.github.io/raven/guide/getting-started/](https://martian56.github.io/raven/guide/getting-started/)
- Language reference: [https://martian56.github.io/raven/guide/language-reference/](https://martian56.github.io/raven/guide/language-reference/)
- Standard library: [https://martian56.github.io/raven/guide/standard-library/](https://martian56.github.io/raven/guide/standard-library/)
- rvpm: [https://martian56.github.io/raven/guide/rvpm/](https://martian56.github.io/raven/guide/rvpm/)

## Technologies Used

<p>
  <a href="https://www.rust-lang.org/"><img src="https://cdn.simpleicons.org/rust" alt="Rust" width="34" height="34" /></a>
  <a href="https://www.typescriptlang.org/"><img src="https://cdn.simpleicons.org/typescript" alt="TypeScript" width="34" height="34" /></a>
  <a href="https://github.com/features/actions"><img src="https://cdn.simpleicons.org/githubactions" alt="GitHub Actions" width="34" height="34" /></a>
  <a href="https://www.docker.com/"><img src="https://cdn.simpleicons.org/docker" alt="Docker" width="34" height="34" /></a>
</p>

## Star History

<a href="https://www.star-history.com/?repos=martian56%2Fraven&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=martian56/raven&type=date&theme=dark&legend=top-left&sealed_token=Crj5o_2OEA2-wcrzi-7xRap-VRqtbtuU5Gf3nU_ctCQNqy53dr25fH5VPH5hETwBGb0lTI4iq8lc0JjIgC73ePV-DRpnvJoT2WnVZDUIIZAMReYXXCZKVg" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=martian56/raven&type=date&legend=top-left&sealed_token=Crj5o_2OEA2-wcrzi-7xRap-VRqtbtuU5Gf3nU_ctCQNqy53dr25fH5VPH5hETwBGb0lTI4iq8lc0JjIgC73ePV-DRpnvJoT2WnVZDUIIZAMReYXXCZKVg" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=martian56/raven&type=date&legend=top-left&sealed_token=Crj5o_2OEA2-wcrzi-7xRap-VRqtbtuU5Gf3nU_ctCQNqy53dr25fH5VPH5hETwBGb0lTI4iq8lc0JjIgC73ePV-DRpnvJoT2WnVZDUIIZAMReYXXCZKVg" />
 </picture>
</a>

## Repo Activity
![Alt](https://repobeats.axiom.co/api/embed/e187d96a01084aee8baae40ab0638927b2032dec.svg "Repobeats analytics image")

## Contributors

<a href="https://github.com/martian56/raven/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=martian56/raven" alt="Contributors" />
</a>

## Community

- Contributing guide: [CONTRIBUTING.md](./CONTRIBUTING.md)
- Code of conduct: [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)
- Security policy: [SECURITY.md](./SECURITY.md)

## License

MIT License. See [LICENSE](./LICENSE).
