# Development

## Setup and checks

rearview uses [mise](https://mise.jdx.dev) to install its development tools
and to run its tasks. Install mise first; it provides everything else. CI
runs the same tasks, so `mise run check` on your machine runs the check CI
runs.

- `mise.toml` specifies each tool and its version, including the Rust
  toolchain.
- `mise.lock` records each tool's download URL and checksum for every
  platform.

Then install the tools and run the checks:

```sh
mise install
mise run check
```

`mise run check` runs these tasks in parallel and does not rewrite files. Run
one alone with `mise run <task>`.

| Task                  | Fails when                                                                                           |
|-----------------------|------------------------------------------------------------------------------------------------------|
| `check-toolchain-pin` | `rust-toolchain.toml` and `mise.lock` specify a different Rust version or components                 |
| `check-scripts`       | a bash task or script has a syntax error                                                             |
| `format-check`        | Rust code is not formatted                                                                           |
| `clippy`              | Clippy reports any warning                                                                           |
| `test`                | a test fails                                                                                         |
| `test-compare-perf`   | `scripts/compare-perf.sh` misreports two stub binaries' medians, speedups, counts or per-run figures |
| `build`               | a package does not build                                                                             |

On Windows, tests started by `cargo` create their temporary files in `target`
(see `.cargo/config.toml`). Exclude the project folder from antivirus
real-time scanning: it otherwise reads every file the tests write.

On Windows, a test fixture drops its session cache, and anything else with
the cache database open, before the cache's folder, or uses `TemporaryCache`
or `TemporaryCacheDirectory`: Windows does not delete a folder that contains
an open file, and the folder then stays in `target`. After changing test
fixtures, count the `.tmp*` folders in `target` before and after
`mise run test`, while no other test run uses `target`. The count stays the
same, or rises by one when a worker thread was running as the tests ended.
`rearview-test-session-root` stays in `target`; every run reuses it.

## Versions and dependencies

rearview is an application, not a library. Every version change is a
deliberate edit that a reviewer sees.

- Specify an exact version for every dependency, tool, GitHub Action and CI
  runner: never a range, `latest` or a moving tag.
- Pin a GitHub Action to a commit, with its version in a comment.
- The lock files fix what `Cargo.toml` and `mise.toml` cannot: `Cargo.lock`
  holds the version of every transitive dependency, and `mise.lock` each
  tool's download and checksum. Never regenerate a lock file from scratch,
  for example by deleting it or running `cargo generate-lockfile`.
- Change a direct dependency or a tool in `Cargo.toml` or `mise.toml`: a
  one-line manifest change is easier to review than a lock file update.
  Change a transitive dependency alone, with
  `cargo update -p <crate> --precise <version>`.
- Bump a mise tool by editing its version in `mise.toml`, then run
  `mise lock <tool>` and `mise install`. `mise install <tool>` resolves the
  version again and ignores `mise.lock`.

Dependency policy:

- Do not update every dependency at once, as `cargo update` without a
  package does.
- Review every dependency update: read what changed in the dependency
  between the two versions.
- Do not trust semantic versioning. A patch or minor update gets the same
  review as a major one.
- Dependency resolution ignores a crate version published less than 14 days
  ago (`global-min-publish-age` in `.cargo/config.toml`). To resolve to a
  younger version, such as a security fix, set
  `CARGO_REGISTRY_GLOBAL_MIN_PUBLISH_AGE="0 days"` for that one command.
- Remove a dependency with the last code that uses it. `mise run check`
  fails on an unused dependency (`unused_dependencies` in `Cargo.toml`),
  except a dev-dependency or a dependency that another dependency also
  uses: Cargo doesn't report those.

## Design principles

- **No surprises, no needless strictness.** rearview behaves as the user
  would expect from what they see. A rule stricter than they expect makes
  them fail at the task and then diagnose why; a rule looser than they
  expect gives them what they didn't ask for. Examples:
  - A UUID pasted in either case finds its session, because UUIDs are
    case-insensitive.
  - An OpenCode `ses_` ID matches exactly, because its case distinguishes
    one ID from another.
  - Every filter (the time range, the workspace, excluded projects, the
    agent) hides the same sessions from the list and from search results, so
    no row appears under a query and disappears when the query is cleared.
    Session-ID lookup is the one exception.
- **Everything an agent can find, the user can find, and the reverse.** The
  TUI and the `rearview agent` commands read one cache and run one search.
  Do not give the agent commands a store, index or search path of their
  own.
- **Fallback modes only on request.** Add a fallback mode only when the
  maintainers ask for it as product behaviour. Otherwise, new code that
  cannot do its job stops and reports why. Each fallback mode is a second
  code path to test and maintain.
- **Compute a fact once.** When discovery or a parse computes a fact about
  a session, such as its sub-agent transcripts, store it with the session
  (`SessionStub`, `ListedSessionEntry`, `Conversation`) and read it from
  there. Do not add a lookup that computes it again, and do not read or
  parse a transcript again to recover a fact an earlier step dropped.
- **Name every thread.** Start a thread in product code through
  `std::thread::Builder`, and a rayon pool through
  `ThreadPoolBuilder::thread_name`, with a name of at most 15 characters,
  the length Linux keeps. Crash reports, debuggers and profilers show the
  name.
- **A one-off clean-up is a `DropGuard`.** Run a clean-up that one function
  needs on every exit, a panic included, through `std::mem::DropGuard`. A
  guard that a struct stores or another function receives stays a named
  type with `Drop`, such as `LiveBatch`: its name and doc comment explain
  what holding it means.

## Agent protocol design

Coding agents read the output of the `rearview agent` commands and type
the next command. An agent composes that command from parts: the addresses
and flags that the output and the skill showed it, and the conventions of
tools it already knows, such as grep. Every command it can compose from
those parts is the interface it expects.

First principles:

- **Least surprise.** A part means what it meant where the agent last saw
  it.
- **Consistency.** The same input causes the same action on every command.
- **Nothing to memorise.** The output and the skill text are enough to
  compose a command. A difference between commands that the agent has to
  remember from documentation is a defect.

git shows both sides. `HEAD~10` names the same commit in every git command
that accepts a revision. `a..b` and `a...b` select different commits in
`git log` and in `git diff`: for the changes on `b` since it left `a`, the
user types two dots in one command and three in the other, and has to
remember which.

Rules that follow from them. A pull request that decides a new rule for
the protocol adds it here, in the same pull request:

- **Output gives the agent what its next step needs.** Leave content out
  only to fit the budget or the request, and print how to read it: an
  address, a recipe or a flag. Leave out what the agent cannot act on.
  - A filter reports what it finds in content the flags hide: `--match`
    prints the `hidden` records of the hidden messages that match, and, for
    a shown message whose only match is in a hidden part, the message's
    record without content lines. It counts both in
    `hidden-matched-messages=`. A message with a match in a shown part
    prints that match.
  - Hidden sub-agent messages after a session's own message print one
    `hidden` record per sub-agent, however their messages interleave.
- **A command the agent can compose works.** rearview runs it, or gives the
  nearest useful answer and reports what it did:
  - Every command that accepts a ref accepts every address a command
    prints, and applies to the messages at that address.
  - A call's address, `m7.2`, or a range of calls, `m7.2..4`, names the
    calls and their results on every command: `outline` prints a record for
    each, `within` searches them and `--match` slices them. The rest of the
    calls' message is outside it.
  - An anchor, `ma_…`, is an address after the ref on every command, and
    names the message `--anchor` names.
  - `,` separates the items of a list, refs included, because a shell
    doesn't end a command at it: `refs=` prints `ch_…:m3,ch_…:m5`, and
    `read` reads the list in one argument. In a list, an address without
    a conversation ref uses the conversation ref before it: `ch_…:m3,m5`.
  - An argument that is an address alone uses the conversation ref of the
    argument before it: `read ch_…:m3 m5` reads m3 and m5.
  - A flag has one meaning on every command. A command that accepts a flag
    without effect prints an `ignored-flag` warning naming the flag as
    typed.
  - A command rejects a flag of another command when no record or recipe
    pairs the flag with it. The `invalid-flag` error names the commands
    whose help lists the flag, read from the parser's definitions, and
    doesn't suggest an alternative.
  - Where grep or another common tool has a name and a behaviour for a
    feature, use both: a hit, its context, `-A`, `-B` and `-C`, inclusive
    ranges. One spelling has one meaning.
  - `-B`, `-A` and `-C` count lines around a `--match` match and messages
    around a hit or a ref. A count of messages, such as `--tail`, counts a
    call and its results as one. On a call's ref, a context flag doesn't
    remove any record the read prints without it: the read covers the
    call's message whole, the messages to the last one containing a result
    of the call, and the counted messages before and after them. The call
    and its results print whole, whatever the visibility flags; the rest
    prints by the visibility flags.
  - Two spellings that read as equal are equal (least surprise): `m7` and
    `m7..m7` read the same messages, and `m7..` reads to the last message.
  - A recipe names a flag's value by the flag's name (nothing to memorise):
    `hit=m8` is `--hit m8`, `lines=4..9` is `--lines 4..9`, and
    `match=cargo%20test` is `--match "cargo test"`, percent-encoded. A recipe
    of a sliced read repeats its slice.
  - A continuation repeats its command's own flags: the continued read
    prints hidden messages as `hidden` records, and the omitted part as
    the read without a budget prints it. A page doesn't end between a
    session's own message and the `hidden` records of the sub-agent
    messages after it: a sub-agent's ref would show those messages.
    Limit:
    - A truncated read of a sub-agent's ref continues with the report's
      ref, such as `<ref>:m7`. That ref also reads the sub-agent messages
      after the report, such as a fork's `s3:m1`.
  - A clear request that cannot be met exactly gets what exists and a
    record of the difference: a range that ends past the last message is
    read or searched to the last message, and `last=` names that message. A
    read whose `--hit` is outside its range reads the range and names the
    hit in `hit-outside=`.
  - An error is for a request without any answer. It names the command
    that works, and it does not fault a ref the output printed.
  - When rearview can compute the value that fixes the request, the error
    names it in a field and in its detail, as the flag's value:
    `budget-too-small` prints `minimum=508` and `rerun with --budget 508`.
- **A field name has one meaning in every record** (consistency).
  `subagents=` with a number counts sub-agents; a count of their messages is
  `subagent-messages=`.
- **A filter flag accepts its field's value** (nothing to memorise):
  `--agent grok` selects the sessions with `agent=grok`.
- **The word for content left out names what shows it** (nothing to
  memorise). A flag shows `hidden` content; a larger `--budget` shows
  `over-budget` content.
- **An address names its container first:** `s3:m5`, not `m5 s3`.
- **`agent search` lists sessions in the session list's order for the same
  query and time window** (consistency). Under a window, both
  search the messages inside it and the title, summary and project name.
  Both search only text a view of the session shows: a sub-agent
  transcript's title and metadata rows aren't searched.
- **A hit and the viewer's next match (`n`) show the same line**
  (consistency): a hit's preview is the next match's first stop in the
  hit's message, `origin=` is the session list's label, and `terms=K/N`
  marks a line containing K of the query's N terms. Limits:
  - A lexical or exact search without a time window shows the session
    list's line as a session's first hit.
  - Hybrid search sorts a session's hits by score.
  - `--after` and `--before` narrow the messages a hit can be in.
- **Fill the grid before adding an address form or a flag.** List each
  agent command against each address form and each flag. A rejected cell
  is a decision the pull request states, not a default of the parser.
- **A command rejected by rearview in an agent test is a finding.** Report
  rejected commands, grouped by shape, beside the answers: a run whose
  answers are all correct can contain them.

## Tests

Unit tests are fast, isolated and repeatable. The target: the test suite runs
in under a minute on a slow Windows machine, not counting compilation. When
the suite's time jumps, find the test that caused it and make that test
cheaper.

Tests do not touch real conversations: they read fixture sessions from
temporary directories.

### Test types

| Type                   | Where                                              | Runs                                |
|------------------------|----------------------------------------------------|-------------------------------------|
| Unit tests             | `#[cfg(test)]` modules under `src/`                | `mise run test`                     |
| Integration tests      | `tests/`                                           | `mise run test`                     |
| Script test            | `mise-tasks/test-compare-perf`                     | `mise run test-compare-perf`        |
| Semantic model parity  | `src/semantic/fastembed/parity_record.rs`, ignored | by hand, after a fastembed upgrade  |
| Runtime library lookup | `mise run test-dynamic-ort`                        | CI                                  |
| Release binary check   | `mise run verify-semantic-search`                  | the release workflow, on each build |

- Unit tests are most of the suite. They are sociable: each tests behaviour
  through real pieces together, not through test doubles of its
  collaborators. The tests over every provider's fixtures are unit tests
  too.
- Integration tests run the built binary or check the repository:
  - `agent_cli.rs` runs the binary's `rearview agent` commands and checks
    their output. `tests/common` points every agent's session location and
    the cache at a temporary directory.
  - `debug_search.rs` checks the stage records `--debug-search` prints,
    their order and the evidence count.
  - `shared_code_names_no_agent.rs` fails when shared code names an agent
    instead of reaching it through its provider.
  - `mise_tasks.rs` checks that each script in `mise-tasks/` is the command
    its task runs.
  - `cargo_manifest.rs` checks that semantic search is always built in.
- The parity test is the one test outside the everyday run. It downloads
  and loads the semantic model, and its result changes only when fastembed
  does. After a fastembed upgrade, run
  `cargo test --lib load_model_embeds_as_fastembeds_loader_does -- --ignored`
  to refresh the parity record.
- The Linux release build loads ONNX Runtime at run time from a bundled
  library (the `release-dynamic-ort` feature). `test-dynamic-ort` tests how
  that build finds the library.
- `verify-semantic-search` checks that a release binary loads the semantic
  model and computes embeddings for a seeded history.

### Test first, whenever reasonable

- A bug fix starts with a test that fails on the bug (red), then the fix
  makes it pass (green).
- A new feature or other change starts with its test when the new behaviour
  can be expressed as a test up front.
- While exploring an implementation direction, or writing something new
  without an obvious test structure, write the tests once the design
  settles. Tests written that early cost time and constrain a design that is
  still changing.

### Real pieces, test doubles at the edges

- Test behaviour through entry points such as a TUI `App` action,
  `load_sessions_with_cache` or an agent command, with real pieces: fixture
  transcripts and a session cache in temporary directories
  (`SessionCacheStore::under`), and a `RootEnvironment` the test builds.
- Use test doubles at the system's edges: the clock, the terminal, the
  network and other agents' CLIs.
- A function with complex logic may be driven through every case with test
  doubles as its collaborators, when tests through real pieces already cover
  that function. A token-usage forecast, for example, would be tested over
  many numeric inputs, not over transcripts.
- Do not replace any other internal collaborator with a test double: each
  piece's tests would pass while no test runs the two pieces together.

### Mutation testing

A good test fails when the logic it covers changes in any way. Check a test
by breaking that logic, such as inverting a condition, removing a step or
moving a boundary by one, and running the test again. A test that still
passes does not cover that logic.

### Test-only fields

- Observe behaviour through effects the code already has: what the cache
  stores, sentinel text in a fixture, what a test double at the edge
  recorded.
- Add a `#[cfg(test)]` field, counter or accessor to a production type only
  when every alternative costs far more. The pull request states the reason,
  reviewers check it, and a comment beside the field explains why it exists.

### Coverage across agents

- When agents share a behaviour, test it once, over every provider: in
  `src/history/provider/contract_tests.rs`, and through each provider's
  every-record fixture (`ProviderFixture::every_record_session`).
- Add a new record kind to its agent's every-record fixture, so every
  coverage test that reads `every_record_sessions` covers it.
- Keep provider-specific tests to what is specific to that agent's storage
  or records.

### Test size

Size a test matrix by what a missed case costs the user. Sweep every value
only where a missed case would lose data, crash rearview or show stale
content as current. Truncation, layout and similar logic get a sample at
fixed steps, plus one test for each regression found.

### Names and messages

- Test names do not start with an article: `read_fits_each_sampled_budget`,
  not `a_read_fits_each_sampled_budget`. Write `single` or `multiple` when
  the claim depends on quantity.
- A test name that states what does not happen uses `doesnt`, or `dont`
  after a plural subject: `unknown_id_doesnt_link`,
  `empty_hidden_parts_dont_print_atom`.
- Assertion messages state the expectation the assertion checks:
  ``"the shards restore once `sessions.bin` is gone"``. Add the actual value
  when the assertion does not print it:
  `"the override replaces every default: {overridden:?}"`.
- Messages that state the failure, such as
  `"output exceeds budget {budget}: {output}"`, predate this rule. Reword
  one when its test is next edited.

## Performance

Measure a performance improvement against main with
`scripts/compare-perf.sh`. It times each stage of `agent search` and of the
session list's search:

```sh
scripts/compare-perf.sh \
  --base <main-binary> --base-cache <scratch-dir> \
  --candidate <branch-binary> --candidate-cache <other-scratch-dir> \
  <query>...
```

- Build both binaries with `--release`, each with its own scratch cache.
- Ideally run five rounds on a quiet machine, so one disturbed run does not
  move the median.
- Rerun the script when one round's `others` or `disk MB` stands out from the
  other rounds'. Its per-run table shows each run's CPU time, other
  processes' CPU time (not on macOS) and every process's disk use, the
  binary's own included.
- Before reporting a wall-time difference that CPU time doesn't show, find
  its cause: other processes, the binary's own disk reads, or a change in how
  the binary waits or spreads its work over threads.

| Figure | Pull request | Changelog |
| --- | --- | --- |
| Median, base and candidate | Per stage, total | — |
| Speedup: median, base / candidate | Per stage, total | Total |

Measure other changes the same way when a large effect on performance is
likely.

## Text

- Use the words in [GLOSSARY.md](GLOSSARY.md), one for each concept.
- New prose, comments and test names use British spelling. Identifiers from
  libraries keep theirs.
- Write "without", not "with no": "a tool result without text".
- Name a key by its action, then the key in backticks: "session ID copy
  (`I`)", not a bare `I`.
- Name a mode by what it is, such as summary mode (`tools·sum` in the
  status bar), not by the keys that reach it.

## Commits

- A small change is one commit. A larger change is a series of logical
  commits; each message explains its part of the design.
- Put a refactoring, such as a rename, in a commit of its own, and build the
  change on it in the next. Reviewers can then check that the refactoring
  does not change behaviour, and read the logic change alone.
- Squash review changes and corrections into the commit that added the code
  they change: `git commit --fixup=<commit>`, then
  `git rebase --autosquash <base>`. The history then shows each commit as
  written, without review commits, and blame points at the commit that
  explains the code.
- Commit messages:
  - The subject is imperative and names the behaviour that changed, not the
    files or symbols.
  - The body opens with the changed behaviour or result, then the defect,
    constraint or tradeoff that required it.
  - Leave out what the diff shows. The length tracks the change: a small
    fix may need only the subject.
  - Name the tests the commit adds and the behaviour they protect, not that
    existing tests still pass.

## Pull requests

- A pull request changes what its task needs. Leave what you notice along
  the way, such as an existing US spelling, for a change of its own:
  unrelated edits enlarge the diff a reviewer reads.
- The title names the user-visible effect, not the mechanism. A change
  without a user-visible effect starts its title with `(internal) `.
- The body uses these headings, in order:
  1. **The bug**, or **The change** for a feature: the user-visible problem
     or effect.
  2. **After this change**: what the user sees now.
  3. The cause, then the fix, each under its own heading.
  4. **Validation**: two to four lines naming the groups of behaviour the
     tests cover, not individual tests.
- `mise run check` passes.

## Changelog

- Add an entry under `## Unreleased` at the top of `CHANGELOG.md`, creating
  the heading when the last release retitled it. A release retitles that
  heading with its version and date, and refuses to run unless exactly one
  exists; see [RELEASE.md](RELEASE.md).
- Group entries under `### Security`, `### Enhancements`, `### Fixes` and
  `### Changes`. `### Changes` holds a behaviour change that is neither a
  fix nor an enhancement, such as a flag's new argument or a one-time cache
  rebuild.
- Group fixes under `#### All agents`, then one `#### <agent>` heading for
  each agent, then ``#### `rearview agent` commands``.
- For a release with too many entries to scan as one list per class (a
  judgement call):
  - Add `### Highlights` above the classes: up to five bullets for the
    largest changes and upgrade costs, each opening with the bold name of
    its `####` heading.
  - Group each class's entries under `####` topic headings, such as
    `Performance`, `Session list`, `Viewer` and
    `` `rearview agent` commands ``, in place of the fix headings above. A
    heading used in several classes keeps its name and its place in the
    order.
  - Group fixes to a session's content shown in the viewer, exports,
    `agent read` or search under `#### Session content: all agents`, then
    one `#### Session content: <agent>` heading for each agent, before
    ``#### `rearview agent` commands``.
- Group work without a user-visible effect under `### Internal: <area>`.
- A fix starts with the verb and the symptom: "Fix …". A speedup is an
  enhancement, stated as a ratio.
- An entry under `## Unreleased` describes the net behaviour. A later change
  to an unreleased feature or fix updates that entry instead of adding its
  own.
- Do not add an entry for a CI or lint gate.

## Workflows

- **Writing a provider:** [PROVIDERS.md](PROVIDERS.md) covers the registry
  contract every provider follows and each agent's storage.
- **Upkeep with an agent's releases:**
  [workflows/provider-releases.md](workflows/provider-releases.md) reviews
  the releases an agent shipped since its last review, and records them in
  PROVIDERS.md.
- **Releasing rearview:** [RELEASE.md](RELEASE.md) covers the changelog,
  the version bump, publishing and the Homebrew tap.
