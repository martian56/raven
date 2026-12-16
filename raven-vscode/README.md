# Raven Language

[Raven](https://github.com/martian56/raven) is a statically typed systems language with a small runtime. This extension adds VS Code support for `.rv` files: highlighting, snippets, and a few editor conveniences.

**Docs:** [raven documentation](https://martian56.github.io/raven/) · **Language & compiler:** [GitHub](https://github.com/martian56/raven)

---

## Features

- **Syntax highlighting** for Raven source, including PascalCase types, traits, generics, `match` arms, `${...}` string interpolation, `c"..."` and `"""..."""` strings, ranges, and `extern` blocks
- **Snippets** for common patterns (bindings, functions, control flow, classes, enums, traits, impls, `match`, comprehensions, lambdas, concurrency, `defer`, imports, `main`, printing)
- **Comments & brackets**: line comments (`//`), block comments, sensible bracket/indent behavior for `.rv` files
- **Language server** (`raven lsp`): errors as you type, hover with types and signatures, go to definition (into the standard library too), find references, completion for members after `.` and for `std` modules, the document outline, and formatting
- **Run Raven File**: runs the current file or its package in a terminal (see below)

The extension does not embed the compiler; the language server is the `raven` you have installed. When it is turned off, or that `raven` has no `lsp` command, the extension falls back to hovers and completions for built-in functions, keywords, and types.

---

## Requirements

The language server and the **Run Raven File** command expect a `raven` executable on your system `PATH`, or set `raven.path` in your settings to its full path. After installing a new `raven`, run **Raven: Restart Language Server**.

- Install a [release build](https://github.com/martian56/raven/releases), or build from source using the instructions in the main repository.

If `raven` is not installed, you still get highlighting and snippets.

---

## Using Run Raven File

1. Open a `.rv` file (or pick one in the Explorer).
2. Either:
   - **Command Palette** (`Ctrl+Shift+P` / `Cmd+Shift+P`) → **Raven: Run Raven File**, or  
   - **Right-click** the file in the editor or Explorer → **Run Raven File**.

What it runs depends on the file:

- in a package (a folder with an `rv.toml`), a file under `src/` runs the package with `rvpm run`, so its dependencies resolve, and a `*_test.rv` file runs `rvpm test`
- any other file, including a package's examples, runs on its own with `raven run <file>`

Compiler errors and program output both appear in that terminal.

## Settings

| Setting | Default | Meaning |
|---------|---------|---------|
| `raven.path` | `raven` | The `raven` executable used by Run Raven File and the language server. With a full path, the `rvpm` next to it is used for packages. |
| `raven.languageServer.enabled` | `true` | Start the language server (`raven lsp`). |

To format on save, add `"[raven]": { "editor.formatOnSave": true }` to your settings.

---

## Snippets

Type the prefix, then **Tab** to expand:

| Prefix | Use for |
|--------|---------|
| `let`, `leti`, `var`, `fun`, `fune`, `fung` | Bindings and functions |
| `if`, `ifelse`, `elif`, `ifv`, `match` | Branches and pattern matching |
| `while`, `loop`, `for`, `foreach`, `forenum` | Loops |
| `comp`, `dcomp`, `lambda` | Comprehensions and lambdas |
| `class`, `classg`, `enum`, `trait`, `traitm`, `impl`, `implfor` | Types, traits, and methods |
| `import`, `from`, `extern`, `defer`, `assert` | Modules, FFI, deferral, and checks |
| `spawn`, `task`, `channel`, `channelb` | Concurrency |
| `print`, `printi`, `main` | Output and program entry |
| `derive`, `repr`, `macro` | Attributes and macros |
| `toany`, `cast` | Runtime reflection |

---

## Feedback & contributing

- **Bugs & ideas:** [Issues](https://github.com/martian56/raven/issues)
- **How to contribute:** [Contributing](https://github.com/martian56/raven/blob/main/CONTRIBUTING.md)
- **Extension source** (grammar, snippets, commands): [`raven-vscode/`](https://github.com/martian56/raven/tree/main/raven-vscode) in the same repo

---

## License

[MIT](https://github.com/martian56/raven/blob/main/LICENSE)
