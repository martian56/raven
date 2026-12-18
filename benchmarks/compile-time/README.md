# Compile-time benchmark

A representative Raven corpus and a runner that measures how long the
compiler takes to build it. The benchmark runs in CI on every push and
pull request that touches the compiler or the corpus, so compile-time
regressions surface early.

## Corpus

The corpus lives under `corpus/`: one entry file `corpus/main.rv` that
imports and exercises every module under `corpus/modules/`. It totals
roughly 10k lines (run the generator to see the exact count printed).

Each module carries a varied mix of language constructs so the type
checker and monomorphizer do real work rather than re-checking one
repeated shape:

- Plain structs with methods (vectors, nodes).
- Generic classes (`Pair[T]`, `Wrap[T]`) with generic methods, including
  a method-level type parameter (`mapped[U]`).
- Enums matched in `match` expressions, including a payload-carrying
  `Option[int]`.
- A trait with multiple impls and a trait-bounded generic function.
- Free generic functions, recursion, `while` and `for` loops, and `if`
  expressions.

Concrete types are keyed off each module index, so the compiler sees
distinct struct layouts, enum tags, and monomorphized instantiations
across the corpus. The corpus only needs to compile; its `main` prints a
single deterministic integer.

### Regenerating

The corpus is deterministic and committed, so CI does not regenerate it.
Re-run the generator after changing the module shape or count, then
commit the regenerated `corpus/`:

```bash
benchmarks/compile-time/generate.sh          # default module count (~10k lines)
benchmarks/compile-time/generate.sh 80       # custom module count
```

## What is measured

The compiler has a single build path today. There is no separate
debug-build and release-build mode for a Raven program, so the benchmark
measures the wall-clock time the release-built `raven` binary spends
compiling the corpus (`raven build corpus/main.rv -o <tmp>`), which is
the meaningful number. The runner takes the best of a few runs to damp
runner noise and prints every run plus the best time.

The issue targets (under 5s and under 30s for the corpus) are tracked
through the printed time and the absolute ceiling below.

## The CI gate

CI does not compare against a stored number. The `benchmark` job builds the
compiler from the pull request and from the tip of `main` on the same runner
and runs `ab.sh BASE NEW`, which compiles each case with both and compares
the compiler's own cost:

- With `valgrind` installed (as in CI), the cost is the number of
  instructions the compiler process retires, counted by cachegrind. The
  external linker runs as a child process and is not traced. Counts move
  by well under 1% between runs and runners, so the gate fails when the
  pull request needs more than 3% more instructions than `main` on any case.
- Without `valgrind`, the cost is the sum of the `RAVEN_TIMINGS` phases
  before `link`, from 7 alternating runs of the two compilers, and the
  allowance is 10%.

The cases cover the paths that grow fastest with program size:

| case | what it is |
|------|------------|
| `corpus62` | the committed corpus under `corpus/` |
| `corpus124` | the same generator at 124 modules, written to a temp dir |
| `diamond` | 10 layers of 2 modules of 10 functions, each importing both modules below it (`gen_cases.py diamond`) |
| `samename` | 300 generic classes that all define `get` (`gen_cases.py samename`) |
| `strmatch` | one `match` on a string with 3,000 literal arms (`gen_cases.py strmatch`) |

The gate also fails when the pull request's cost on `corpus124` is more than
2.3 times its cost on `corpus62`, which catches work that grows faster than
the program.

```bash
# compare two builds locally (time mode on Windows)
PYTHON=python bash benchmarks/compile-time/ab.sh path/to/old/raven path/to/new/raven
```

| Variable | Default | Meaning |
|----------|---------|---------|
| `RAVEN_AB_METRIC` | `instructions` with valgrind, else `time` | What to compare. |
| `RAVEN_AB_PAIRS` | 1 (instructions), 7 (time) | Runs per compiler and case; the median is kept. |
| `RAVEN_AB_MAX_RATIO` | 1.03 (instructions), 1.10 (time) | Allowed new/base cost per case. |
| `RAVEN_AB_MAX_GROWTH` | 2.3 | Allowed cost(124 modules) / cost(62 modules). |

## Wall-clock runner

`run.sh` (Linux) and `run.ps1` (Windows) time the committed corpus and apply
two checks against the best measured time. They are for local tracking; CI
uses `ab.sh`:

1. Regression: the best time must stay within the stored baseline scaled
   by the threshold percentage.
2. Absolute ceiling: the best time must stay under `RAVEN_BENCH_CEILING_S`
   seconds.

The measured time is always printed so trends are visible even when both
checks pass.

### Baseline

The baseline is `baseline.txt`, a single integer in milliseconds taken
from a Linux run of `run.sh`. Refresh it after an intentional change that
moves compile time.
When `baseline.txt` is absent or empty, the regression check is skipped
and only the ceiling and the printed time apply.

Wall-clock runs of the corpus on GitHub-hosted runners ranged from about
640 to 1470 ms for the same code, which is why CI compares against `main`
on the same runner instead of against this number.

### Environment variables

| Variable | Default | Meaning |
|----------|---------|---------|
| `RAVEN_BENCH_THRESHOLD_PCT` | `25` | Regression allowance over the baseline, in percent. |
| `RAVEN_BENCH_CEILING_S` | `60` | Absolute wall-clock ceiling, in seconds. |
| `RAVEN_BENCH_RUNS` | `3` | Number of timed runs; the best is kept. |
| `RAVEN_BENCH_SKIP_BUILD` | `0` | Set to `1` to reuse an existing release build. |

## Running locally

```bash
benchmarks/compile-time/run.sh
```

```powershell
benchmarks\compile-time\run.ps1
```

Windows numbers run higher than CI because MSVC linking is slower than
the gcc link on the Linux runner; the baseline tracks the Linux number.

## Compared with Go

`go_corpus.py` writes the same program in Go: one package per module with
the same structs, methods, enums, generics, interface, loops, and recursion.
To compare, give Go a fresh build cache that already holds its standard
library, so it compiles and links every corpus package from scratch:

```bash
python benchmarks/compile-time/go_corpus.py 62 /tmp/go-corpus
export GOCACHE=$(mktemp -d)
go build std
time (cd /tmp/go-corpus && go build -o corpus .)
time raven build benchmarks/compile-time/corpus/main.rv -o corpus
```

On a Windows x86_64 desktop (best of 5), `go build` took 3327 ms and
`raven build` 766 ms, with Raven also compiling its own standard library on
every build.

## Small programs

Building each program in `benchmarks/runtime` (ms, best of 3, Windows
x86_64). Go has its standard library cached and the program edited before
each build, so it recompiles the program but not the library:

| program | raven | go | rustc -O3 | clang -O2 |
|---|---|---|---|---|
| fib | 258 | 965 | 285 | 260 |
| maps | 252 | 904 | 539 | 268 |
| nbody | 249 | 937 | 367 | 277 |
| sieve | 246 | 960 | 319 | 267 |
| strings | 245 | 943 | 341 | 277 |
| trees | 247 | 912 | 351 | 261 |

About 145 ms of each Raven build is linking.
