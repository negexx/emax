# Self-hosted AMD CI runner — hardening

> This machine holds a copy of the game. A careless runner setup can leak those files or let anyone who opens a pull request run code on it. Follow every item before registering the runner; re-check after any workflow change.

## Threat model

| Threat | How it happens | Countermeasure |
|--------|----------------|----------------|
| Stranger runs code on the machine | A workflow triggered by a fork's PR (or a comment) runs on the self-hosted label | Self-hosted jobs trigger only on `push` to `main`, `schedule`, `workflow_dispatch`; repo-name guard; private repo preferred |
| Game files leak | Artifacts, caches, logs, crash dumps or snapshots uploaded from a game-data run | No artifact or cache uploads from self-hosted jobs, not even numeric results; logs never print game paths or contents |
| Malicious dependency or action | A compromised crate or action runs with the runner's rights | Runner account has read-only access to the game and nothing else; actions pinned by SHA; `Cargo.lock` committed |
| Persistence between jobs | A job leaves files or processes behind | Ephemeral runner (`--ephemeral`) or a job-completed cleanup hook wiping `_work` |
| Credential theft | Runner shares a user profile with your browser, SSH keys, tokens | Dedicated local user with no other credentials |

## Repository settings

1. Keep the repository **private** while the self-hosted runner is attached. GitHub's own guidance is that self-hosted runners should not serve public repositories, because forks can run code on them.
2. If the repo must become public: Settings → Actions → General → "Require approval for all external contributors" on, and keep the self-hosted job triggers below. Better: move GPU jobs to a separate private repo that pulls `main`.
3. Settings → Actions → General → Workflow permissions: "Read repository contents" only; don't allow Actions to create or approve PRs.
4. Register the runner at repository level (not org-wide), with labels `self-hosted, windows, amd-gpu`.

## Machine and account

1. Create a **standard (non-admin) local Windows account**, e.g. `emax-runner`, used for nothing else: no browser profile, no Microsoft account, no SSH keys, no `gh` login.
2. Install the runner under that account as a service (`config.cmd --runasservice --windowslogonaccount .\emax-runner`). It needs outbound HTTPS to GitHub only; open no inbound ports.
3. Keep Windows Update, Defender and the GPU driver current; record the driver version in each benchmark result.
4. Prefer `--ephemeral` registration (one job, then re-register) or set `ACTIONS_RUNNER_HOOK_JOB_COMPLETED` to a script that deletes the job's `_work` folder and kills leftover `emax-*` processes.

## Game files

1. Store the game outside the runner's work directory, e.g. `D:\emax-game\` — never inside the repo checkout or `_work`.
2. Grant the runner account **read and execute only**: `icacls D:\emax-game /grant emax-runner:(OI)(CI)RX /inheritance:r` plus your own account full control. The copy-on-write overlay writes to a scratch folder inside `_work`, which is wiped after each job.
3. Set `EMAX_GAME_DIR` in the runner service's environment (the runner's `.env` file in its install folder), never in a workflow file or a GitHub secret.
4. BCPack tables and any other user-supplied files live beside the game with the same ACL.

## Workflow rules (enforced in review — see `.claude/rules/ci-workflows.md`)

- Self-hosted jobs: `runs-on: [self-hosted, windows, amd-gpu]`, triggers `push` (branches: `main`), `schedule`, `workflow_dispatch` only.
- Second guard on each such job: `if: github.event_name != 'pull_request' && github.repository == '<owner>/emax'`.
- `permissions: contents: read`; no secrets passed to self-hosted jobs.
- No `actions/upload-artifact`, `actions/cache` or `rust-cache` steps, and no `insta` snapshot writes from game-data runs; results are numbers written to the job summary.
- Third-party actions pinned to a full commit SHA.

## Checklist before first run

- [ ] Repo private (or the public-repo measures above)
- [ ] Dedicated standard user, runner installed as a service under it
- [ ] Game folder outside `_work`, ACL read-only for the runner user
- [ ] `EMAX_GAME_DIR` in the runner's `.env`, not in GitHub
- [ ] Ephemeral registration or cleanup hook in place
- [ ] Every self-hosted workflow reviewed against the rules above
- [ ] A dry run with a dummy game folder shows no uploads and no game paths in the log

## If you suspect compromise

Remove the runner in Settings → Actions → Runners, disable the `emax-runner` account, rotate any token the machine ever held, and re-image or wipe the account before re-registering.
