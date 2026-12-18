# Getting started

Raven is a compiled, statically typed language that reads like Python with braces. The toolchain lexes,
parses, resolves, type checks, lowers to MIR, and emits a native binary
through Cranelift, linking against the Raven runtime.

This page takes you from a single source file to a compiled binary, then
to a managed project with `rvpm`.

## Install

Download the installer or archive for your platform from the
[releases page](https://github.com/martian56/raven/releases): `.deb`,
`.rpm`, or `.tar.gz` for Linux, and `.msi` or `.zip` for Windows. Each
installs the `raven` compiler and the `rvpm` package manager and adds them
to your `PATH`. The Linux builds need glibc 2.34 or newer (Ubuntu 22.04,
Debian 12, RHEL 9, or later).

Compiling a program also needs a C linker on your machine: the MSVC build
tools on Windows, or `cc`/`clang` on Linux. The compiler uses it to link
the final binary.

With Docker, the `ghcr.io/martian56/raven` image has `raven`, `rvpm`, and a
C linker. Tags follow releases (`3.8.0`, `3.8`, and `latest`):

```bash
docker run --rm -v "$PWD":/app ghcr.io/martian56/raven:latest rvpm build
```

A compiled program does not need Raven to run, so a Dockerfile can build
in this image and copy the binary into a small runtime image (see the
README for an example). By default it is a native executable but not a
fully static one: on Windows it needs the Microsoft Visual C++ runtime
(`vcruntime140.dll` and the Universal C Runtime), and on Linux it links
glibc and `libgcc_s` dynamically. On Linux, `--static` builds a binary with
no dynamic dependencies (see [Static Linux binaries](#static-linux-binaries)).
In GitHub Actions, use the
[`martian56/setup-raven`](https://github.com/martian56/setup-raven) action
instead.

To build from source instead (for contributors, or to track the latest
commit):

```bash
git clone https://github.com/martian56/raven.git
cd raven
cargo build --release
```

The binaries land in `target/release/`. Add that directory to your
`PATH`, or call the binaries by full path.

### Static Linux binaries

`raven build --static` (or `static = true` under `[build]` in `rv.toml` for
`rvpm build`) links the program against musl instead of glibc. The result
has no dynamic dependencies, so it runs on any x86_64 Linux, including
Alpine, `FROM scratch`, and `gcr.io/distroless/static` images. TLS roots are
built in, so no `ca-certificates` package is needed.

It needs `musl-gcc` (`apt install musl-tools` on Debian and Ubuntu) and the
runtime library built for musl, `libraven_runtime_musl.a`, which the Linux
release ships next to the regular one. From a source checkout, build it with
the script CI uses, which also merges in Rust's own unwinder (the `libgcc_eh`
that `musl-gcc` would pick is built for glibc):

```bash
rustup target add x86_64-unknown-linux-musl
bash .github/tools/musl_runtime.sh release target/release/libraven_runtime_musl.a
```

The compiler then finds it next to `target/release/raven`; elsewhere, point
`RAVEN_RUNTIME_LIB_MUSL` at it. Bundled `[ffi]` C sources must be compiled
for musl too: set `CC=musl-gcc`.

A two-stage Dockerfile:

```dockerfile
FROM ghcr.io/martian56/raven:latest AS build
WORKDIR /app
COPY . .
RUN raven build --static main.rv -o app

FROM gcr.io/distroless/static
COPY --from=build /app/app /app
ENTRYPOINT ["/app"]
```

## Your first program

Every program starts at `fun main()`. Create `hello.rv`:

```rust
fun main() {
    print("Hello, Raven!")
}
```

`print` accepts any value that implements `ToString` (the core traits
are always in scope) and appends a newline.

## Compile and run

`raven build` compiles a source file to a native binary. Pass the output
path with `-o`:

```bash
raven build hello.rv -o hello
./hello
```

On Windows the produced binary has a `.exe` extension:

```powershell
raven build hello.rv -o hello.exe
.\hello.exe
```

The build runs the full pipeline (lex, parse, resolve, type check, HIR,
MIR, Cranelift, link). A type or syntax error is reported with the file,
line, and column, and no binary is produced.

To compile and run in one step, use `raven run hello.rv`, or just
`raven hello.rv`. Arguments after the file go to the program. A command
name always wins: `raven check` is the `check` command even when a file
named `check` exists.

To try code without writing a file, start the REPL by running `raven`
with no arguments. See [The REPL](repl.md).

## A managed project with rvpm

For anything past a single file, use `rvpm`, the package manager. It owns
the project layout, dependencies, and the build.

Scaffold a new project:

```bash
rvpm new my_app
cd my_app
```

`rvpm new` writes this layout:

```
my_app/
  rv.toml        # the package manifest
  .gitignore     # ignores the generated target/ directory
  src/
    main.rv      # the entry point, defining fun main()
    main_test.rv # a first test; run it with rvpm test
```

To start a library instead (a package others import rather than run), use
`rvpm init --lib`, which scaffolds `lib.rv` at the root in place of
`src/main.rv`. `rvpm new <name>` does the same in a fresh directory.

The generated `rv.toml`:

```toml
[package]
name = "my_app"
version = "0.1.0"
edition = "v3"

[dependencies]
```

Build and run the project:

```bash
rvpm run
```

`rvpm run` compiles `src/main.rv` to `target/raven-out/<name>` (with a
`.exe` extension on Windows), then runs it and forwards any arguments
after `run` to your program. Use `rvpm build` to compile without running.

## Next steps

- Coming from Python? [Raven for Python developers](python.md) lists the
  differences you will hit first.
- [A guestbook HTTP server](tutorials/http-server.md): `rvpm new`, paste the
  first step's code into `src/main.rv`, and `rvpm run` serves a page in under
  a minute.
- [Testing your code](tutorials/testing.md) covers `rvpm test` and
  assertions.
- [Editor setup](editor.md) installs the VS Code extension.

The [language reference](language-reference.md) covers every construct, the
[standard library](standard-library.md) the bundled modules, and the
[rvpm guide](rvpm.md) dependencies and the lock file.
