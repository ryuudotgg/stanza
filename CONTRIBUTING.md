# Contributing

## Setup

Stanza is a Rust crate, `crates/stanza`, with a Bun workspace around it for the tests, the scripts, the npm packages and the docs site, which is a member at `docs/`. `rust-toolchain.toml` pins the Rust toolchain, so rustup installs it on first use. From the root, install the Bun dependencies and build:

```
bun install
cargo build --release
target/release/stanza --check scripts
```

The build writes two binaries to `target/release`. `stanza` is the CLI that ships. `stanza-dev` is a development binary that is never released: its subcommands print internal state as JSON for the tests and scripts that need more than the CLI shows, such as `batch`, which formats many sources over one process, and `catalog`, which prints the rules, flags and hook registrations the docs are generated from.

## Checks

From the root:

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
RUSTFLAGS="--cfg fuzzing" cargo check --locked --manifest-path fuzz/Cargo.toml --bins
cargo build --release
bun run check
bun run typecheck
bun run self-check
bun run test
```

`cargo test` runs the crate's unit tests. The `cargo check` line compiles the four fuzz targets against the committed `fuzz/Cargo.lock`, on the root toolchain, with the `fuzzing` cfg that cargo-fuzz sets and that the library's `fuzzing` module needs, so a change that breaks a target or leaves the fuzz lock stale fails before the weekly fuzz run. `check` runs oxlint and oxfmt over the TypeScript in `scripts`, `tests` and `docs`. `check:fix` applies their fixes. `typecheck` runs TypeScript without emitting files. `self-check` runs the release binary on the repository's own TypeScript. `test` runs every Bun test file in parallel workers against `target/release/stanza` and the `stanza-dev` beside it, so build first. Set `STANZA_BIN` to test another `stanza` binary; its directory must also hold a `stanza-dev`.

CI runs `check` and `typecheck` on Ubuntu. It runs the cargo checks, `self-check` and `test` on Ubuntu and macOS, except the fuzz target check, which runs on Ubuntu only. The macOS job starts only after the other two jobs pass.

## Fixtures

`tests/fixtures` has a directory for each rule id, plus directories for cases such as `braces-enforced`, `extensions`, `ignore`, `reference-precision`, and `untouched`. Each case is a pair: a `.before` file and an `.after` file with the same name and extension, which can be any supported extension Stanza formats, such as `.ts`, `.tsx`, `.mjs` or `.cjs`. A case whose after file still has findings lists them in a `.findings` file, one `line:col rule` row each.

Not every directory holds pairs. `codex/` holds captured Codex hook events and a rollout transcript that the hook tests read, and `hook/reason/` holds the sources whose Stop hook reason the hook protocol page prints. Parser inputs that are not pairs, such as a file with a BOM, CRLF line ends or a syntax error, go in `tests/parse-cases` instead.

`tests/fixtures/.oxfmtrc.json` pins the line width of every pair to 100, and a copy of the fixtures keeps that width only if it keeps the file. The formatter rounds in `tests/formatter.test.ts` copy each directory without it, so every formatter runs with its own default width.

`tests/fixtures.test.ts` checks every before and after pair. A fix must match the after file, change only blank lines, brace tokens and the line break under a header whose braces it removed, and produce the same result when run twice. The after file must keep the program's shape. `--check` on that file must report exactly the findings listed in `.findings`, or none without one.

Docs pages include example files from `tests/fixtures`. For a docs example, add a fixture pair and include its files in the page instead of pasting the code.

## Bench, Corpus and Parity

Build before running the benchmark:

```
cargo build --release
STANZA_REPO=/path/to/repo bun run bench
```

`bun run bench` runs `bun scripts/bench.ts`. It times `stanza --check` on one tiny file, fifty files from the named repo, and an export of the whole repo at HEAD, then `stanza hook` events against the export, and prints the median of each row with the git processes it spawns. `STANZA_REPO` names that repo. The Write row runs in its own scratch repo instead and checks that the hook formatted the file it wrote. `RUNS` sets the number of runs, with a default of 10. `STANZA_BIN` names the binary to time in place of `target/release/stanza`, as it does for the tests. `STANZA_BASE` names a second binary to time in every row, run by run in turn with the first, and its rows end `(base)`. `SPAWNS=1` prints the arguments of every git call.

Judge the binary on real code with:

```
bun scripts/corpus.ts --binary target/release/stanza [--include-generated] [--braces] <dir>...
```

The corpus run formats every file through `stanza-dev batch`, the development binary built beside the CLI you name, and reports files that break each invariant: idempotence, preservation, program shape, fixable left, agreement, directives, full hunk, empty hunk, explain, and crash. The explain check asks the binary to explain every line that carries a finding and fails when a line comes back without one or the answer reports an error. It also reports parse failures. Generated files are skipped unless you pass `--include-generated`. `--braces` enables brace removal for every file. The program shape and directive checks parse both sides with `oxc-parser` in `scripts/oracle.ts`, pinned to the same oxc version as the crate.

The corpus run judges one binary and keeps no record between runs. To check that a change leaves output, findings and explanations alone, build the base commit into another directory and compare the two binaries:

```
git worktree add /tmp/stanza-base origin/main
cargo build --release --manifest-path /tmp/stanza-base/Cargo.toml
bun scripts/parity.ts --reference /tmp/stanza-base/target/release/stanza --candidate target/release/stanza --explain-all tests/fixtures .
```

`scripts/parity.ts` runs both binaries over the same inputs in each mode (check, JSON, fix, stdin, explain and hunks), prints every difference in stdout, stderr, exit code, written files and git calls, and exits 1 when any exists. `--explain-all` explains every finding line instead of a sample of five per file. `--corpora` adds the corpus repositories under `~/Projects` that its usage lists, `--mutate` adds a seeded mutated copy of every input, and `--isolate` copies each file alone into scratch so neither side reads config.

## Width Tables

`crates/stanza/src/engine/widths.rs` holds the column width of every character under Prettier, Biome and oxfmt. `crates/stanza/src/engine/sequences.json` holds what each formatter measures for a set of emoji sequences and other multi character strings, and a Rust test checks Stanza's measure against it. Regenerate it after bumping any of the three in `package.json`:

```
bun install --frozen-lockfile
bun scripts/width-tables.ts
```

`scripts/width-tables.ts` asks the installed formatters themselves: Prettier through its `getStringWidth`, Biome and oxfmt by formatting a line per character at a known width and reading which lines stay whole. The emoji bases in `PICTOGRAPHIC` come from the Unicode data of the Bun that runs the script, so it refuses to run on a Bun other than `.bun-version`, and when an installed formatter differs from its pin. Two runs write the same bytes. A Rust test fails when a pin in `package.json` moves without a regenerated table.

## Fuzzing

`fuzz/` is a [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) crate outside the workspace. It pins its own nightly in `fuzz/rust-toolchain.toml`, so run its commands from `fuzz/`, where rustup picks that toolchain up:

```
cd fuzz
rustup toolchain install
cargo install cargo-fuzz --version 0.13.2 --locked
```

There are four targets, each with its own check:

| target       | input                                                         | fails when                                                                                                                                                                                                                                              |
| ------------ | ------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `format`     | one selector byte (extension, braces, width), then the source | the fix panics, does not parse, changes the text again on a second fix, leaves a fixable finding, or changes the program's shape as `scripts/oracle.ts` compares it                                                                                     |
| `hook_input` | the hook's stdin, Claude transcripts and Codex rollouts       | `hook_input` or either reader panics, a reader returns a relative path, or two reads of the same bytes disagree                                                                                                                                         |
| `git_diff`   | `git diff` output                                             | parsing the diff into changed lines panics                                                                                                                                                                                                              |
| `globs`      | a pattern up to 1 KB, a NUL byte, then a path up to 4 KB      | the EditorConfig, formatter override, gitignore or config glob code panics, or takes too long to decide: 100 ms or more for gitignore, override and config globs, and for EditorConfig the larger of 100 ms and 250 ns per pattern byte times path byte |

Seed the corpora, then run a target. The seeds come from the maintained inputs in `fuzz/seeds/`, which are always read, from the paths you name, by default this repository, and from the git history of each path that is a repository. Only new seeds are written and counted. `--target <name>` seeds one target alone, as each Fuzz job does. Pass exports of the corpus repositories too, for the JavaScript and TypeScript they hold:

```
bun scripts/fuzz-seeds.ts . /tmp/kingshot-export
cd fuzz
cargo fuzz run --fuzz-dir . format corpus/format -- -max_total_time=600
```

Pass `-max_len=5121` after `--` to `globs`, so libFuzzer can grow inputs to a full pattern and path.

A failure writes the input to `fuzz/artifacts/<target>/` and prints the panic. Replay it, or shrink it first:

```
cargo fuzz run --fuzz-dir . format artifacts/format/crash-<hash>
cargo fuzz tmin --fuzz-dir . format artifacts/format/crash-<hash>
```

Turn the input into a Rust test in the module that failed before fixing it. A `globs` timing failure is measured on instrumented code, several times slower than a release build, so time the same call in a release build before calling it a regression. The Fuzz workflow runs every target for 15 minutes each Monday and on demand, and uploads any failing input as an artifact named `fuzz-<target>`.

## Docs Site

`docs/` is a Fumadocs app built with Next.js. Pages live under `docs/content/docs`. The site is served at `stanza.ryuu.gg` and deployed by Vercel, with a preview for each pull request.

From the repo root, start the dev server on port 3000:

```
bun run --cwd docs dev
```

Inside `docs/`, build the site with:

```
bun run build
```

The docs build runs `docs/scripts/validate.ts`, which checks links and requires every page in the sidebar. Root tests check that docs facts about CLI flags, rule summaries, release assets, and hook registrations match the code. Change the code and page together. No CI job builds the docs site.

## Releases

### Notes

A pull request that changes something a user of the CLI, the hook or the npm package would notice adds one Markdown note in `.tegami/`. Tests, CI, the docs site and refactors need no note.

Name the file `.tegami/<date>-<topic>.md`, with the date the note was written as `YYYY-MM-DD` and the topic in lowercase words joined by hyphens, such as `.tegami/2026-10-02-blank-line-fix.md`. The date keeps a release's entries in the order they were written.

A note names the package and its bump, then gives each change a `###` heading and one paragraph:

```md
---
packages:
  "@ryuugg/stanza": patch
---

### 🐛 Blank lines inside template literals are left alone

`--fix` no longer removes blank lines that sit inside a multiline template literal.
```

Start each heading with the emoji of its category, a space, then the title:

| Emoji | Category | Use it for                                                                |
| ----- | -------- | ------------------------------------------------------------------------- |
| 🚨    | Heads up | A change users must act on, such as a breaking change or a removed option |
| ✨    | New      | A new capability                                                          |
| 🎨    | Improved | Existing behaviour that works better or faster                            |
| 🐛    | Fixed    | A bug fix                                                                 |

There is no internal category, because a change no user would notice takes no note.

The title says what changed for the user in a few words, in sentence case with no trailing period. Name the outcome, not the work: "Explain counts lines like an editor", not "Fix off by one in explain".

The body is one plain paragraph in the present tense, saying what the user notices now, and what happened before when that helps. Put commands, flags, rules and file names in backticks. Leave out "This PR" and the pull request number, since the changelog links the pull request itself.

A note holds no other heading, list, table, code block or second paragraph. Give each change its own heading: a pull request with two unrelated changes has two headings, in one note or in two.

### What a release looks like

Tegami turns the pending notes into a section at the top of `CHANGELOG.md`. The section carries the date, then the entries grouped under the categories in the order of the table above, leaving out a category with no entry:

```md
## 0.4.0

_October 26, 2026_

### 🎨 Improved

- **Release binaries start faster** ([#146](https://github.com/ryuudotgg/stanza/pull/146))\
  The binaries on the GitHub release ship precompiled bytecode, so each run starts a few milliseconds sooner.

### 🐛 Fixed

- **Explain counts lines like an editor** ([#158](https://github.com/ryuudotgg/stanza/pull/158))\
  `stanza explain` treats a final newline as the end of the last line rather than the start of another.
```

Each entry links the pull request that added its note, read from the `(#158)` a squash merge puts at the end of its commit title. A note that reached `main` another way links its commit instead. The Publish workflow copies the section into the GitHub Release, so both read the same.

### Checking notes

```
bun run tegami version --dry-run
```

This checks every note in `.tegami/` and prints the section the Release workflow would write, changing no file. The version run makes the same checks and refuses, naming the note, a file name of another shape, a note with no frontmatter or no heading, text above the first heading, a heading other than `###`, a heading without a category or a title, or a body that is not one plain paragraph. Without that check, Tegami would drop a note with no frontmatter or no heading and say nothing.

### Bumps

Under 1.0, the bump follows the change, not the pull request's Conventional Commit type. A new capability or a breaking change is a minor. Extending or correcting existing behaviour is a patch.

#106 is a `feat:` pull request, but it extended which generated files are skipped, so its note is a patch.

### Packages

npm gets seven packages that share one version. `@ryuugg/stanza` holds only `src/launcher`, a script that execs the binary from the platform package installed beside it, or finds it through Node.js or Bun when the install put it elsewhere, and depends on the six `@ryuugg/stanza-<platform>` packages under `npm/` as exact version optional dependencies. Each platform package declares its `os`, `cpu` and, on Linux, `libc`, so an install pulls only the one for the machine. A note names `@ryuugg/stanza` alone: Tegami bumps the platform packages with it and rewrites the pinned versions.

The binaries come from the Release Build workflow, which builds the six targets with cargo's `dist` profile on native runners, the four Linux ones through cargo-zigbuild so zig compiles the C of the mimalloc allocator against the target libc, links the two glibc builds against glibc 2.17, checks that floor, archives them, and packs all seven packages. The `dist` profile is `release` with fat LTO and one codegen unit, kept apart so `cargo build --release` stays quick for the tests. The workflow runs on pull requests that touch the crate or the packaging, and the Publish workflow calls it before it publishes. To pack locally, put the six `stanza-<platform>` binaries in a directory and run:

```
bun scripts/packages.ts stage <dist>
bun scripts/packages.ts pack <out>
```

`stage` copies each binary and `LICENSE.md` into its package under `npm/`, and `pack` writes `stanza.tgz` and one `stanza-<platform>.tgz` per platform into `<out>`.
