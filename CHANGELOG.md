# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-08

First release: continuity agents across OpenCode and agy.

### Added

- `arferry session ls` across both runtimes, with subagent trees, the owning
  agent per session, and `-a/--all`, `-n/--limit`, `-w/--workspace`,
  `-u/--unlinked`, `--agent`, `--archived`, `-q/--quiet`, `--json`.
- `arferry session transcript <id>`: deterministic reduction of a native
  transcript, with `--stat`, `--tools`, `--errors`, `--json` and
  `--max-tool-output`.
- `arferry session exec <id>`: resume a session in its own runtime
  (`opencode -s <id>` / `agy --conversation <id>`), `--switch` to move the
  agent's HEAD, and pass-through runtime arguments.
- `arferry agent` commands: `ls`, `show`, `create`, `attach`, `detach`,
  `reorder`, `set-persona`, `rename`, `status`, `merge`, `rebase`.
- `arferry persona` commands: `ls`, `show`, `create`, `update`, `rename`.
- `arferry agent handoff` group: `switch`, `status`, `diff` (`--stat`),
  `brief`, `commit`, `log`, `show`. Per-target cursors make "what happened
  since you left" explicit; committed handoffs are stored as artifacts.
- `arferry gc`: plan by default, `--apply` after Y/N. Snapshots every
  session at full fidelity before deleting it; `--unlinked`, `--archived`,
  `--include-active` widen the target set. agy and OpenCode are both
  supported, agy through its file/index cascade and OpenCode through
  `opencode session delete`.
- `arferry completion <shell>` for bash, zsh, fish, elvish and powershell.
- Global SQLite ledger at `$XDG_DATA_HOME/arferry/ledger.db` (schema v5,
  migrated automatically) with agents, personas, ordered session hops,
  per-target cursors, snapshots and deliveries. Snapshots and handoff
  artifacts live next to it as plain files.

### Changed

- Digesting was renamed: `session digest` is now `session transcript`, and
  the agent-side delta moved into the `handoff` command group.
- `arferry ls` lists agents; native sessions are `arferry session ls`.

[Unreleased]: https://github.com/medanisjbara/agent-re-ferry/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/medanisjbara/agent-re-ferry/releases/tag/v0.1.0
