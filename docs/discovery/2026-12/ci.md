# CI discovery: where the pipeline runs work it does not need

Scope: `.github/workflows/*` and `.github/dependabot.yml` of the public repo. Read-only investigation; nothing was changed or triggered.
Data: GitHub Actions API, the last 60 runs of each workflow (CI and Evals: 2026-11-04 to 2026-12-11, about 37 days), job durations from `started_at`/`completed_at`, step timings, and three full job logs. "jm" = job-minutes (sum of job wall durations). Hosted-runner minutes are free on a public repo, so the cost that matters is wall time and runner contention, not money. If the repo ever goes private, macOS bills 10x and Windows 2x.

## 1. Baseline (measured)

### 1.1 Volume in the window

| Workflow | Runs sampled | Trigger mix | Job-min | Notes |
|---|---|---|---|---|
| CI | 60 | 48 PR, 7 push to main, 5 weekly schedule | 1,144 | Windows 520, macOS 260, Linux 363 |
| Evals | 60 | 51 PR, 9 push | 249 | all Linux; 74 of 120 legs did real work |
| Evals lock | 60 | 58 PR-target, 2 push | 4.5 | 13 `startup_failure` (all Dependabot PRs), 12 cancelled |
| Security review | 60 | PR | 10 | only the 10 s scope job ran; the review job was skipped in 60 of 60 (see 5) |
| Download stats | 60 | daily schedule | 10 | about 10 s per run |
| Dependabot Updates | 60 | dynamic | 78 | about 54 s median |
| Release | 36 (since July) | tag push | about 65 per tag | 12-32 min macOS legs; deliberately uncached |
| Build whisper sidecars | 2 | manual | n/a | |

CI + Evals + Evals lock + Security review = **1,407 jm** in the window. Split by who triggered it:

| Source | Job-min | Share |
|---|---|---|
| Dependabot PRs (first run of each PR) | 481 | 34% |
| Dependabot PRs, repeat runs after a rebase | 281 | 20% |
| Owner PRs | 374 | 27% |
| Push to main (CI + Evals) | 247 | 18% |
| Weekly schedule | 10 | 1% |

Dependabot is 54% of all CI time. 24 Dependabot PRs are open now.

### 1.2 Per-job durations (successful runs, median)

| Job | n | Median | Max | Real failures |
|---|---|---|---|---|
| Rust (windows-latest) | 43 | 13.4 min | 18.9 | 11 |
| Rust (macos-latest) | 43 | 5.9 min | 10.9 | 12 |
| Rust (ubuntu-22.04) | 43 | 5.0 min | 9.2 | 12 |
| Dependency audit | 52 | 69 s | 93 s | 21 |
| MCP sidecar release build | 26 | 39 s | 110 s | 1 |
| Frontend | 21 | 58 s | 76 s | 0 |
| rustfmt | 43 | 16 s | 24 s | 0 |
| Detect changes / ci-ok | 60 | 5 s / 4 s | 11 s | n/a |
| Evals leg (when it runs) | 74 | 190 s | 267 s | 2 |
| Evals leg (nothing to evaluate) | 46 | 7 s | | |

Queue: root job p50 2 s, p90 68 s, max 185 s. Rust legs start a median 5 s after rustfmt ends, p90 1-2.5 min, max 6 min (macOS). The long tails occur when Dependabot opens several PRs at once.

### 1.3 Typical run cost

| Scenario | CI jm | Evals + lock + scope jm | Total jm | Wall |
|---|---|---|---|---|
| Rust PR, warm cache (owner) | 23.5 | 6.6 | 30.1 | 12.8-13.5 min |
| Rust PR, cold cache | 31.9 | 6.6 | 38.5 | 17-18 min |
| Frontend-only PR | 1.1 | 0.5 | 1.6 | 1.5 min |
| Merge to main, Rust change | 24.2 (mean 29.1) | 6.5 | 30.7 | 13.3 min |
| Merge to main, frontend-only | 1.1 | 0.4 | 1.5 | 1.5 min |
| Dependabot cargo PR | 24.1 | 6.3 | 30.4 | 15 min |
| Dependabot npm PR | 2.2 | 0.2 | 2.4 | 1.5 min |

Wall time of a Rust run is the Windows leg (13.4 min), not the sum.

### 1.4 Where the Windows leg goes (median, warm cache)

Checkout 8 s, toolchain 19-21 s, cache restore 28 s (783 MB), clippy 49-87 s, tests 649 s. Inside the tests: compile 1m30, then run time of the heaviest binaries on Windows vs Linux:

| Test binary | Windows | Linux | macOS |
|---|---|---|---|
| fly-evals unit tests (one test, `the_scorer_catches_a_naive_harness...`, is 56 s on Linux) | 115 s | 58 s | 52 s |
| fly-storage `migration_v3` | 81 s | 17 s | 36 s |
| fly-storage lib | 78 s | 5 s | 2 s |
| fly-app lib | 67 s | 11 s | 5 s |
| fly-context `context` + `memory` | 82 s | 3 s | 5 s |

`cargo test --workspace` runs the roughly 45 test binaries one after another. The IO-heavy storage tests are 5-15x slower on Windows.

### 1.5 Cache behaviour

- Only main saves (`save-if`), PRs restore. Windows 783 MB, Linux 679 MB, macOS 568 MB per key.
- 94 successful Rust legs: 58 warm, 36 cold (restore step 1-4 s instead of 20-60 s). Cold penalty (median job): Windows +241 s, macOS +106 s, Linux +154 s, which is 8.4 jm and about 4 min wall per Rust run.
- **Right now the repo holds no Rust cache at all.** `actions/cache` lists 6 caches: one sidecar cache and five npm caches. GitHub evicts caches unused for 7 days; main has had no push since 2026-11-16 and the weekly schedule does not run the Rust matrix. The next Rust PR is cold on all three OSes.

### 1.6 Who catches what (failure sample)

12 Rust runs failed.
- 6 failed identically on all three OSes: compile, clippy and test errors from Dependabot bumps (sysinfo twice, ort twice, rusqlite, one cargo group).
- 5 owner-PR pushes failed `Tests` on **Windows only** while macOS and Linux tests passed (clippy failed everywhere in those runs, a lint change in the stable toolchain judging by the branch that fixed it). The branches were Windows-path and updater fixes; I did not read each log to confirm the cause, but only the Windows leg reported a test failure.
- 1 run (a sidecar-path PR) failed clippy on macOS and Linux but passed on Windows, i.e. a unix-only lint Windows cannot see.
- macOS never failed on its own in the window. macOS tests never failed unless Linux and Windows failed too.
- Audit failed 21 of 52 runs, every time for a real finding (cargo-deny advisories since 2026-11-09 on main's own tree, npm advisories since 2026-11-21). No other job reports these. The weekly schedule caught them first on 11-09.
- rustfmt: 0 failures in 43 runs. Frontend: 0 in 21. Sidecar: 1 (a Dependabot rusqlite bump).
- Workflow lint: 2 runs, both zizmor failures on Dependabot action bumps.

## 2. Findings (what is wasteful)

1. **Dependabot rebase fan-out.** Each time main moves in a way that conflicts with `Cargo.lock` (a release bump does), Dependabot rebases every open cargo PR. Each rebase re-runs the full 3-OS matrix plus both eval legs, about 30 jm. On 2026-11-15, 5 main pushes caused 10 Dependabot cargo runs (about 300 jm) and nearly all were red or waiting for review. Repeat runs after rebases total 281 jm (20% of everything).
2. **The same scorer test runs on three OSes.** One test in fly-evals (the scorer-vs-harness check) takes 56 s on Linux, 115 s on Windows, 52 s on macOS and has no platform dependence. The Evals workflow runs the same suite again on Linux, twice (see 3).
3. **The two Evals legs do the same work.** `--gate security` and `--gate quality` both build the scorer and run the whole `ci` suite (150 s each) and only differ in which result gates. Together 74 legs cost 242 jm; one invocation would cost half.
4. **Cold Rust cache is the normal state after a quiet week** (see 1.5). 36 of 94 legs were cold.
5. **`cargo test` runs binaries serially.** Windows tests are IO-bound, with 6-7 min of serial binary time.
6. **rustfmt gates the matrix** for 0 catches in 43 runs; it adds about 20 s of wall to every Rust run.
7. **Small items:** `cargo-deny-action` rebuilds its container (13 s) on every audit run (52 runs); Linux apt install costs 32 s per run.

Already good (do not touch): path gating via `changes`, concurrency cancel of superseded PR runs, `ci-ok` via alls-green, the evals no-op leg at 7 s, `--locked`, `debug = 0`, main-only cache saves, frontend job (58 s total), release workflow deliberately uncached.

## 3. Proposals, ranked by measured job-minutes saved (37-day window)

| # | Change | Saves (window) | Wall effect | Gives up |
|---|---|---|---|---|
| 1 | Dependabot: stop auto-rebase, fewer open PRs | 281 jm (20%) | none on owner PRs | CI results on a Dependabot PR can be stale until you comment `@dependabot rebase`; main's push run still tests the merged result |
| 2 | Evals: one invocation for both gates (owner approval needed) | about 121 jm (8.6%) | none | nothing, if both verdicts are still produced |
| 3 | Skip the duplicated scorer test on Windows and macOS | about 120 jm (8.5%) | -1.9 min on every Rust run | Windows/macOS execution of one platform-independent test (the other 37 fly-evals tests still run everywhere, and Linux runs all 38) |
| 4 | macOS leg: run tests on main, schedule, label; clippy on PRs | about 106 jm (7.5%) | none | macOS unit tests no longer gate PRs (see 3.4) |
| 5 | Warm the Rust cache weekly | costs about 30 jm more than it saves (about 100 saved, 130 spent) | -4 min on the first Rust PR after a quiet week | none; adds a weekly toolchain-drift detector |
| 6 | Try cargo-nextest on Windows (experiment) | estimate 100-200 jm, not measured | estimate -2 to -4 min | process-per-test semantics, needs a trial |
| 7 | Drop `needs: fmt` from the Rust matrix | 0 | -20 s | the fast format fail-gate (0 catches in 43) |
| 8 | cargo-deny via prebuilt binary, trimmed apt install | about 11 + 10 jm | -10-15 s | none |

Combined #1+#2+#3 = about 520 jm, **37% of the window**. Adding #4 gives about 625 jm, 44%.

### 3.1 Dependabot (`.github/dependabot.yml`)

For the `cargo`, `npm /` and `npm /frontend` blocks:

```yaml
    rebase-strategy: disabled      # Dependabot stops rebasing on every main push
    open-pull-requests-limit: 4    # was 10; ten majors pile up and each is a rebase target
```

`@dependabot rebase` on a PR restores a fresh run when you are ready to merge it. Leave `github-actions` (monthly, rarely rebased) alone. Housekeeping that costs no CI: `@dependabot ignore this major version` on PRs that cannot pass (sysinfo, ort, rusqlite showed red in all three attempts) and one `npm audit fix` PR so the audit stops being red on main.

### 3.2 Evals in one pass (owner flag: `evals.yml` is a lock-protected file)

Not a change to what is measured or to thresholds. Either (a) let the runner accept `--gate security,quality` and emit both verdict files, or (b) keep `evals.yml` as is and accept the duplication. (a) halves the Evals job-minutes (a Rust PR goes from 6.3 to 3.2 jm) with the same wall time. It changes `evals/runner` (allowed when no metric moves, per CLAUDE.md) and `evals.yml` (locked, so the owner re-hashes the lock). I did not propose changing the path filter that decides when evals run: Cargo.lock changes in a crate fly-evals links can move retrieval numbers, so those runs are real protection.

### 3.3 Skip the duplicate scorer test (`ci.yml`, Rust job)

```yaml
    strategy:
      fail-fast: false
      matrix:
        include:
          - os: ubuntu-22.04
            skip: ""
          - os: windows-latest
            skip: "--skip the_scorer_catches_a_naive_harness"
          - os: macos-latest
            skip: "--skip the_scorer_catches_a_naive_harness"
...
      - name: Tests
        if: ${{ !cancelled() && steps.stub.outcome == 'success' }}
        env:
          SKIP_ARGS: ${{ matrix.skip }}
        run: |
          read -ra skip <<<"$SKIP_ARGS"
          cargo test --workspace --locked -- "${skip[@]}"
```

`ci.yml` is not in the evals lock set, so this is not a protected-file change. The substring matches `ask_contract::score::tests::the_scorer_catches_a_naive_harness_and_passes_a_strict_one`. Clippy still compiles fly-evals on all three OSes.

### 3.4 macOS tests (optional, owner call)

Evidence for: macOS tests took 142 jm on PRs in the window and never failed alone. Evidence against: platform bugs have happened, and cfg-gated macOS code is spread across `src-tauri/src` and six crates, so a path filter would match most Rust PRs and is not worth building. Proposal: keep macOS clippy on PRs (compiles the cfg(macos) code, 30-45 s warm) and run macOS tests when `github.event_name != 'pull_request'` or the PR has the label `ci-mac`:

```yaml
      - name: Tests
        if: ${{ !cancelled() && steps.stub.outcome == 'success' && (runner.os != 'macOS' || github.event_name != 'pull_request' || contains(github.event.pull_request.labels.*.name, 'ci-mac')) }}
```

Label changes need `types: [opened, synchronize, reopened, labeled]` on the `pull_request` trigger. A macOS-only test regression is then seen after merge instead of before.

### 3.5 Warm the cache (optional, minutes-neutral)

In the `changes` step: `schedule) emit true false true false true ;;` (rust=true on the Monday run). The Monday run then builds both profiles on main and refreshes the key before GitHub evicts it. Cost about 25 jm/week; benefit is skipping the 8.4 jm / 4 min cold penalty and catching stable-toolchain lint drift on Monday instead of on the next PR (that drift cost five red PR runs on 2026-11-15).

### 3.6 nextest experiment (unmeasured)

```yaml
      - uses: taiki-e/install-action@a4d3f3f761dcd95cce1b72cb61cb6d1963438177 # v2.87.30 (already pinned in this repo)
        with:
          tool: cargo-nextest
          fallback: none
      - run: cargo nextest run --workspace --locked
      - run: cargo test --workspace --locked --doc
```

nextest overlaps the IO-bound Windows binaries and gives each test its own process. Risk: tests that rely on shared state inside one process or a fixed temp name will behave differently. Try it on a throwaway branch, compare Windows test time (currently 649 s) before adopting. I did not run it.

## 4. Expected before / after

Recommended set = #1, #3, #7. Optional adds in brackets.

| Scenario | Now: jm / wall | After recommended | With #2 (owner approves) | With #4 (macOS tests off PR) |
|---|---|---|---|---|
| Rust PR (warm) | 30.1 / 13.3 min | 27.3 / 11.1 min | 24.1 / 11.1 | 19.7 / 11.1 |
| Rust PR (cold) | 38.5 / 17.5 min | 35.7 / 15.3 | 32.5 / 15.3 | 28.1 / 15.3 |
| Frontend PR | 1.6 / 1.5 min | unchanged | unchanged | unchanged |
| Merge to main, Rust | 30.7 / 13.3 min | 27.9 / 11.1 | 24.7 / 11.1 | 27.9 / 11.1 (macOS tests stay on main) |
| Merge to main, frontend | 1.5 / 1.5 min | unchanged | unchanged | unchanged |
| Dependabot cargo PR, per main push that conflicts | about 30 jm each | 0 until you ask for a rebase | | |

With #6 (nextest) and #5 (warm cache) working, the Rust wall time could fall to roughly 8-9 min; those two are estimates. Frontend PRs are already at the floor (1.5 min); the only remaining overhead is three tiny always-on workflows (Evals no-op, Evals lock, Security review scope, 0.5 jm in total) and I found nothing there worth the risk of touching the evals trigger.

## 5. Observations that are not about minutes

- `ci-ok` is red for every dependency PR for a reason the PR did not cause: main's tree already fails cargo-deny (2 advisories: a fork-unsafe cookie nonce and an unmaintained chrono) and npm audit (cross-spawn, DOMPurify, minimatch). The PRs that bump those packages each fail on the others. One consolidated fix PR clears it. This is the audit working as designed.
- Evals lock: 13 `startup_failure` runs, all on Dependabot PRs. The check never reports on them. Worth a look if `evals-lock` is ever made required.
- Required checks on main: only `ci-ok` (strict mode off). `evals-security`, `evals-quality`, `evals-lock` are not required, despite the workflow header saying they can be.
- The Security review workflow is dormant: the four federation repository variables are not set, so the review job was skipped in 60 of 60 events (5 of them owner PRs). Only the scope job runs.
- The weekly schedule does not run the Rust matrix, so a new stable-clippy lint is first seen by whichever PR comes next.

## 6. Rejected ideas

| Idea | Why not |
|---|---|
| Drop Windows or macOS from the clippy matrix | Clippy is the only gate for cfg(windows)/cfg(macos) lints (one sample run failed clippy on macOS and Linux and passed on Windows). It costs 30-90 s warm |
| Path-filter the macOS/Windows legs to "platform-specific files" | cfg code is in `pipeline.rs`, `recording.rs`, `models.rs` and six crates; the filter would match nearly every PR and is easy to get wrong |
| Skip the main push run when the PR run covered the same tree | Would save the 247 jm (18%), but needs API calls to pair PR and merge commits and trust data from the PR event. Non-strict main means trees differ often, and the push run is also the only post-merge drift check |
| Make evals skip Dependabot Cargo.lock bumps | Changes when evals run (owner-flagged class) and a lockfile bump in a linked crate can move retrieval metrics |
| Per-PR Rust caches | Tried before (filled the 10 GB cap and evicted main's cache) |
| Merge Evals no-op, Evals lock, Security scope into `ci.yml` | Different triggers (`pull_request_target` for the lock) and lock-protected files; saves 0.5 jm |
| Release workflow caching | Deliberately uncached for supply-chain reasons, runs only on tags (about 65 jm per release) |
| Make `stats.yml` weekly | 10 s per run, 10 min in 60 days; no benefit |
| Windows Defender exclusions or a Dev Drive on the runner | May cut the IO-bound Windows tests but changes a runner security setting or adds a third-party action; unmeasured, and an owner decision if tried |
| Larger runners | Not available on a free public repo plan without billing |
| Self-hosted runner | Persistent state breaks the clean-room guarantee the security workflows assume |
