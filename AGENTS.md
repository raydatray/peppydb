# peppydb

## Planning and implementation
For substantial features or architectural changes:

1. Write a draft plan in `docs/plans/NNNN-<topic>.md` and present the proposal in chat.
2. Iterate on the design and stack with the user before editing code. Update
   the same plan file as decisions are made and open questions are resolved.
3. Once the user gives the go-ahead, finalize the agreed plan and implement
   it autonomously.

Present the proposal in chat:
- Explain the approach, important trade-offs, and open questions.
- Show representative Rust snippets for the core interfaces and algorithms.
- Use Mermaid diagrams when they clarify structure, data flow, or behavior.
- Show the proposed commit stack using the required commit-title format.
  For each diff, explain its purpose and show snippets of the core changes
  where useful.

Plan approval authorizes creating and revising local commits for the agreed
stack, including restacking as needed. Complete and verify the full stack,
and update the plan and relevant design documents before handing the work back.

Keep the stack plan current and provide concise chat updates at meaningful
milestones, such as completing a diff. Surface significant discoveries
and blockers.

Revisit the discussion when discoveries materially change the design or
scope; routine implementation decisions do not require another approval.

Keep planning proportional to the task. Small, well-specified fixes and
mechanical changes can proceed directly when requested.
The user may also explicitly ask to skip planning.

## Documentation

### Stack plans
- Use `docs/plans/NNNN-<topic>.md`, for example
  `docs/plans/0001-bf-tree-insertion.md`. Use the next available four-digit
  sequence number, starting at `0001`.
- Start from `docs/plans/0000-template.md` and adapt it to the stack.
  The number `0000` is reserved for the template.
- Keep one plan per stack, not per commit.
- Include the goal and scope, approach, proposed commit stack, open questions,
  core snippets or diagrams where useful, and verification strategy.
  Link to relevant design documents.
- Track progress with a concise checklist. Record significant discoveries
  and update the plan when the approach or stack changes.
- Retain completed plans as historical records. Current architectural
  intent belongs in `docs/design/`.

### Design documents
- Keep enduring architectural ideas in `docs/design/<topic>.md`, organized
  around components or concepts rather than individual stacks.
- Describe the current design directly. Do not cite plan numbers, commit
  history, or point-in-time benchmark runs; those belong in `docs/plans/`.
- Keep design documents concise and scannable: prefer diagrams and tables over
  long narrative prose.
- Use `.excalidraw.svg` files (with embedded scenes) under
  `docs/design/assets/` for memory and data-structure layouts, and core Mermaid
  (`stateDiagram-v2`, `sequenceDiagram`, `flowchart`) for state machines and
  flows. Avoid beta Mermaid types (`block-beta`, `packet-beta`) that do not
  render across editors.
- For `.excalidraw.svg` diagrams, use the shared style: `fillStyle: "solid"`,
  `roughness: 0`, `#1e1e1e` text on light-pastel boxes (Header `#fff9db` /
  `#d9480f`, Active/Slot `#e7f5ff` / `#1971c2`, Atomic/Warning `#fff0f6` /
  `#c2255c`, Payload/Live `#ebfbee` / `#2b8a3e`, Free/Gap `#f1f3f5` /
  `#868e96` dashed), `Nunito` for prose and monospace (`fontFamily: 8`) for
  identifiers and byte offsets.
- Capture component relationships, important invariants and guarantees,
  and the reasoning behind significant trade-offs.
- Create or update a design document when work establishes or changes
  an enduring architectural decision or guarantee.
- Keep documented guarantees, relevant tests, and implementation
  consistent. Investigate disagreements rather than automatically
  changing one to match another.

### Explanations
- Keep conceptual walkthroughs in `docs/explanations/<topic>.md`.
- Explain how algorithms and systems work with diagrams and concrete examples.
  Cite relevant sources and sections.
- Write standalone explanations for humans rather than chat transcripts.
  Distinguish general concepts from peppydb-specific decisions, which belong
  in `docs/design/`. Link to explanations from relevant plans and design documents.

## References
- Use `docs/references.md` to find relevant background material.
  Read references as needed for the task.
- Cite relevant sources or sections in documentation.
  Record important assumptions and deviations from the source material.

## Documentation style
- Write plans, design documents, and explanations for human review first.
  A reader should be able to understand the goals, decisions, rationale, and
  open questions without reconstructing the conversation.
- Use clear technical English informed by ASD-STE100 principles.
  Treat these as style guidelines rather than a formal compliance requirement.
- Prefer short, direct sentences and active voice. Use consistent terminology
  and define unfamiliar terms or acronyms on first use.
- Make actors, actions, and conditions explicit where ambiguity is possible.
  Preserve precise technical terms, code identifiers, commands, and paths.
- Distinguish requirements, recommendations, assumptions, and open questions.
  Use "must" for requirements and "should" for guidance.
- Use diagrams and representative code snippets where they clarify an idea.
  Record meaningful outcomes rather than transcripts or raw tool logs.
- An optional `## Agent notes` section may contain task-specific execution
  details, such as entry points, verification commands, and implementation
  gotchas. Keep it human-readable too.
- Keep important decisions, constraints, and rationale in the main document.
  Shared agent instructions belong in `AGENTS.md` or skills.

## Build system
Buck2 builds and tests everything. `BUCK` files are the source of truth; the
`Cargo.toml` files outside `third-party/rust/` are generated. See
`docs/design/build-system.md`.

- Run `tools/buck2`, never a `buck2` from `PATH`. It is pinned with DotSlash
  (`brew install dotslash`).
- Every tool is pinned and downloaded by Buck2: stable Rust
  (`build/toolchains/rust_stable.bzl`, updated with `tools/update-rust`), Miri
  nightly and its stdlib crates (`build/toolchains/miri_nightly.bzl`,
  `tools/update-miri`), Go (`build/toolchains/go.bzl`, `tools/update-go`),
  Python (`remote_python_toolchain`), TLA+ TLC and Temurin JRE
  (`build/toolchains/tla.bzl`, `tools/update-tla`), and on Linux Zig, whose
  `zig cc` is the C compiler and the linker driver (`build/toolchains/zig.bzl`). On macOS,
  C/C++ linking uses host Xcode CLT because Apple's `MacOSX.sdk` cannot be
  redistributed.
  `tools/fmt.sh` runs `rustfmt` and `gofmt` from Buck2's pinned distributions,
  and `tools/check-tools` verifies that `rust-toolchain.toml` and `go.mod`
  agree with the Buck2 pins. For the secondary `cargo` and `go` commands, use
  the versions in `rust-toolchain.toml` and `go.mod`.
- After changing a `BUCK` file, run `tools/autocargo` and commit the result.
- To add, change, or remove a crates.io dependency, edit
  `third-party/rust/Cargo.toml`, run `tools/buckify`, and add
  `//third-party/rust:<name>` to the `deps` of the targets that use it. If
  reindeer warns about a build script, add
  `third-party/rust/fixups/<crate>/fixups.toml` with `buildscript.run = true`.
- To add a crate, create its directory under `lib/` (or `bin/` for an
  executable) with a `BUCK` file that uses
  `peppy_rust_library` from `//build:defs.bzl`, list exactly the targets that
  may depend on it in `visibility`, and run `tools/autocargo`. Do not run
  `cargo init` or `cargo new`.
- Release builds: `tools/buck2 run @build/mode/release <target> -- <args>`.
- Miri: `tools/buck2 test @build/mode/miri '<test target>[miri]'`. Buck2
  downloads the pinned nightly; `tools/update-miri` moves the pin.
- TLA+: declare `peppy_tla_test` from `//build:defs.bzl` in a crate's `BUCK`
  file beside its `spec/*.tla` and `spec/*.cfg`. Buck2 downloads the pinned
  Temurin JRE and `tla2tools.jar` lazily; `tools/update-tla` moves the pins.
- Go code is one module at the repository root (`go.mod`, hand-written,
  module `peppydb`). Its `ignore` list keeps the `go` command out of
  `buck-out/`, `target/`, and `third-party/`. A Go package can live in any
  directory: executables under `bin/`, libraries under `lib/`. Each has a
  `BUCK` file whose `package_name` is `peppydb/<dir>`; `tools/fmt.sh`
  checks it. Buck2 `visibility`, not Go's `internal/`, limits importers.
  The `go` command and gopls work from the root.
- The API lives in `proto/`. After changing a `.proto` file, run
  `tools/gen-proto` and commit the generated code beside it: Rust in
  `proto/<api>/<version>/rust/` and Go in `proto/<api>/<version>/go/`. It lints with buf and checks for breaking
  changes against the parent revision.
- To add a Go dependency, import it, run `go get` and `go mod tidy`,
  run `tools/gobuckify-remote`, and add `//third-party/go:<import path>` to
  the `deps` of the packages that use it.

## Verification
Run commands from the repository root. During iteration, use focused checks
such as `tools/buck2 test //lib/bf-tree/...`, or run one unit-test
binary with a filter:
`tools/buck2 run //lib/bf-tree:bf-tree-unittest -- open::`.
For Linux runs, `O_DIRECT` tests, `iptables` partitions, and contended
benchmarks, run directly on Linux (for example WSL2 or CI).

Before completing work that changes code or `BUCK` files, run formatting,
clippy, and the Buck2 test targets affected by your changes (`uquery` over
`rdeps` of the changed files or packages, matching CI):

```sh
tools/fmt.sh
tools/clippy.sh
tools/buck2 uquery 'kind("rust_library|rust_test|go_test|peppy_tla_test", rdeps(//bin/... + //lib/... + //proto/..., owner("<changed-file>") + ...))' \
  | xargs tools/buck2 test
```

(If build configuration under `build/`, `third-party/`, or `tools/` changed,
run `tools/buck2 test //bin/... //lib/... //proto/...` instead.)

Only run the generated-file checks when their inputs changed:

- `BUCK` files or `third-party/rust/Cargo.toml`: `tools/autocargo --check`
- `go.mod` / `go.sum`: `tools/gobuckify-remote --check`
- `proto/**/*.proto`: `tools/gen-proto --check`

Do not run `cargo test` or `go test` locally; Buck2 is the source of truth
and CI runs the secondary Cargo/Go checks.

For each crate allowed to contain `unsafe` code (the `tools/check-unsafe`
allowlist) that was touched by the change, also run its tests under Miri:

```sh
tools/buck2 test @build/mode/miri '//lib/<crate>:<crate>-unittest[miri]'
```

`buck2 test` reports one result per target; use `tools/buck2 run` on a
`-unittest` target to see individual tests. Clippy diagnostics do not fail
`buck2 build`; `tools/clippy.sh` collects them and fails if there are any.

Record additional algorithm-specific checks or benchmarks in the stack plan.
Record verification outcomes in the plan and summarize them at handoff.
Report any unresolved failures or blockers explicitly.

## Version control
- Use Sapling (`sl`) exclusively for version-control operations, including
  status, diffs, history, commits, and stack management.

## Stacked diffs
- Organize work as an ordered stack of small, cohesive commits. Each commit
  represents one reviewable diff and builds on the preceding commit.
- When a stack starts with a plan commit, count it as diff 1 and include it
  in the total number of diffs. Number implementation commits after it.
- Aim for about 300 changed lines or fewer per diff (additions plus deletions
  relative to its parent). This is a reviewability guideline, not a hard limit.
  Large renames, mechanical moves, and similar mechanical changes can exceed
  it. Split larger substantive changes when doing so makes review easier.
- Keep each commit buildable and its relevant tests passing. Include tests
  for a behavior change in the same diff as the implementation.
- Inspect the stack with `sl smartlog`. Check pending changes with
  `sl diff --stat` and individual commits with `sl diff -c <rev> --stat`.
- After revising an earlier commit, use `sl restack` as needed to move its
  descendants onto the updated commit.

## Commit titles
Use this format:

```text
[n/N][plan][section] brief commit title
```

- `n`: the commit's position in the stack, starting at 1 from the base.
- `N`: the total number of commits in the stack; use `[1/1]` for a single diff.
- `plan`: a short label for the overall idea or plan, consistent across the stack.
- `section`: the component or area touched by this diff.
- Use a concise, imperative title. Keep numbering accurate when the stack changes.

Example:

```text
[1/3][bf-tree-insert][layout] define leaf node layout
[2/3][bf-tree-insert][search] implement leaf lookup
[3/3][bf-tree-insert][insert] implement leaf insertion
```

## Unsafe code
- `unsafe` code is allowed only for a specific need that no safe design
  meets. The toolchain denies the `unsafe_code` lint in every crate, and
  `tools/check-unsafe` (run by `tools/clippy.sh`) fails if a crate outside its
  allowlist opts out.
- Adding a crate to the allowlist requires a plan that shows why no safe
  design works, and the user's approval. Keep the raw-pointer code in as few
  modules as possible, give every `unsafe` block a `// SAFETY:` comment, and
  test it under Miri.

## Rust style
- Prefer iterators whenever practical, including transformations, filtering,
  searches, and reductions.
- Use a `for` loop when it makes side-effecting work clearer. Do not force
  such loops into `for_each` just to use an iterator.
- Prefer type inference and binding annotations over turbofish syntax.
  When an explicit type is needed, put it on the binding rather than the
  call (e.g. `collect`, `parse`, or pointer `cast`). Use turbofish only when
  the required generic arguments cannot be inferred from the binding or context.

Preferred:

```rust
let values: Vec<_> = iter.collect();
let count: u64 = input.parse()?;
let bytes: *const u8 = ptr.cast();
```

Avoid:

```rust
let values = iter.collect::<Vec<_>>();
let count = input.parse::<u64>()?;
let bytes = ptr.cast::<u8>();
```
