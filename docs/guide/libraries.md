# Libraries

Packages you can add with `rvpm add <name>`. The same list ships inside rvpm,
so `rvpm search <words>` finds them from the command line:

```bash
rvpm search database
rvpm add nest-orm
```

`rvpm add` with a bare name looks it up here and adds the GitHub path; a name
without its `raven-` prefix works too (`rvpm add postgres`). Any other package
on GitHub can be added by its full path, `rvpm add github.com/<user>/<repo>`.

## Web and networking

| Package | Path | What it does |
| --- | --- | --- |
| `raven-web` | `github.com/martian56/raven-web` | Static-first frontend library where you never write JavaScript |
| `aviary` | `github.com/martian56/aviary` | One chat-completion API across many LLM providers: OpenAI, Anthropic, Gemini, Mistral and more |
| `raven-url` | `github.com/martian56/raven-url` | URL parsing and query-string handling |

## Databases

| Package | Path | What it does |
| --- | --- | --- |
| `nest-orm` | `github.com/martian56/nest-orm` | Database-neutral ORM and safe SQL toolkit for PostgreSQL, MySQL and SQLite |
| `raven-postgres` | `github.com/martian56/raven-postgres` | PostgreSQL client in pure Raven (v3 wire protocol) |
| `raven-mysql` | `github.com/martian56/raven-mysql` | MySQL client in pure Raven with safe parameters |
| `raven-sqlite` | `github.com/martian56/raven-sqlite` | SQLite with the engine bundled in |

## Command-line tools

| Package | Path | What it does |
| --- | --- | --- |
| `raven-clap` | `github.com/martian56/raven-clap` | Command-line argument parsing: flags, options, positionals and a generated help screen |
| `raven-prompt` | `github.com/martian56/raven-prompt` | Interactive terminal prompts: ask, confirm and select |
| `raven-color` | `github.com/martian56/raven-color` | ANSI terminal colors and styles |
| `raven-table` | `github.com/martian56/raven-table` | Aligned text tables for the terminal |
| `raven-log` | `github.com/martian56/raven-log` | Leveled logger with colored output and level filtering |

## Terminal and desktop UI

| Package | Path | What it does |
| --- | --- | --- |
| `plumage` | `github.com/martian56/plumage` | Terminal UI framework: model-update-view apps with widgets, layout, mouse and flicker-free rendering |
| `perch` | `github.com/martian56/perch` | Raw terminal control: raw mode, key and mouse events, terminal size |
| `wingspan` | `github.com/martian56/wingspan` | Display width of terminal text |
| `magpie` | `github.com/martian56/magpie` | Markdown rendered into styled terminal lines |
| `quill` | `github.com/martian56/quill` | GUI toolkit: native windows, a batched OpenGL renderer and a declarative widget set |
| `dusk-plugin` | `github.com/martian56/dusk-plugin` | Write plugins for the dusk terminal editor |

## Config and data

| Package | Path | What it does |
| --- | --- | --- |
| `raven-dotenv` | `github.com/martian56/raven-dotenv` | Load .env files into a typed config |
| `raven-toml` | `github.com/martian56/raven-toml` | Parse a practical subset of TOML: typed values, tables and arrays |
| `raven-ini` | `github.com/martian56/raven-ini` | Parse INI config files |
| `raven-csv` | `github.com/martian56/raven-csv` | Read and write CSV (RFC 4180) |
| `raven-uuid` | `github.com/martian56/raven-uuid` | UUID generation and parsing |
| `raven-validate` | `github.com/martian56/raven-validate` | Field validation that collects every error |

## Listing a library

The list lives in [`packages/index.toml`](https://github.com/martian56/raven/blob/main/packages/index.toml).
To add a library, open a pull request with an entry there and a row on this
page. The repository needs an `rv.toml` and at least one semver tag
(`v0.1.0`), which is what `rvpm add` resolves. See
[Building and publishing a library](tutorials/publishing-a-library.md).
