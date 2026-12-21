# AGENTS.md

Instructions for AI coding agents working in this repository. `CLAUDE.md` is a
symlink to this file.

## Pull Requests

- Open completed pull requests as ready for review and enable auto-merge,
  so required CI controls merging. Do not bypass checks or push directly
  to `main`.
- `main` uses a merge queue. Auto-merge adds the pull request to the queue
  when its required checks pass. The queue tests it on top of `main` and
  the pull requests ahead of it, then squash-merges it. A pull request
  whose checks have already passed enters the queue the same way: arm
  auto-merge. Do not merge directly; GitHub refuses it.
- If the queue removes a pull request, read the failed `merge_group` run.
  Merge `origin/main`, fix the failure, push, and arm auto-merge again.
- Title pull requests as conventional commits,
  `<type>[(scope)][!]: <description>` (the `pr-title` check enforces it).
  Add `!` when operators must act on the change (removed or renamed flag,
  config key or RPC field, on-disk format, consensus-breaking): daily
  releases bump their version from these titles (`docs/releasing.md`).
- Do not request human reviews. Pull requests in this repository need no
  human approval; they merge when required CI passes.
- Do not include implementation plans (step-by-step task lists, agent
  execution plans, `docs/**/plans/` files) in PRs. Keep plans in your session;
  commit only the code, tests, and lasting docs such as specs and ADRs.
- A pull request that changes `.github/workflows/ci.yml` says in its
  description what changed in CI.
- Do not add a content hash that pins a file ordinary pull requests edit
  (documentation, source, workflows). Hashes are for frozen evidence such as
  captured logs and manifests. `conformance/mainnet-rpc/readiness.json` and
  `scope-audit.json` follow this rule.

## Code style

- Follow `docs/style.md`: TigerStyle, adapted so that Go conformance and
  safety stops come first. Split compound assertions, bound loops and
  queues, put units last in names, and give a reason for every lint
  suppression.

## Security reviews

- Before you report a security finding, check "Reviewed reports that are
  not vulnerabilities" in `docs/security.md`. Behaviour that copies a Go
  release for historical app versions is intended, even where Go is wrong.
