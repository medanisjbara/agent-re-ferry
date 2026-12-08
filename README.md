# Agent ReFerry

Move an agent's continuity across runtimes.

```
arferry
```

An agent lives inside the runtime that started it. When it moves to another runtime — or
when quota runs out and it has to — it arrives with no memory of anything that happened
since it left. Agent ReFerry keeps a small local ledger of agents and their presence in
each runtime, so an agent can be linked, resumed, handed off, and committed with
everything it missed.

The thing being moved is continuity, not a chat log. Quota exhaustion is one reason to
cross the boundary; it is not the product.

## Supported runtimes

Currently only two:

| Runtime | Status |
| --- | --- |
| [OpenCode](https://opencode.ai) | supported |
| [agy](https://antigravity.google) (Antigravity CLI) | supported |

Anything else is not supported and not planned until the model is proven on these two.

## Install

With Nix:

```bash
nix develop            # dev shell (rust, pkg-config, cc)
nix build .#arferry    # ./result/bin/arferry
nix profile add .      # or: nix run .
```

Without Nix: any stable Rust toolchain and `cargo build --release`.

## Usage

Native sessions across both runtimes, with the agent that owns each one:

```bash
arferry session ls                 # table; -a subagents, -u unlinked, --archived
arferry session ls -u              # sessions under no agent
arferry session ls -q -n 10        # full ids only, 10 most recent
arferry session transcript <id>     # reduced transcript; --stat, --tools, --errors
arferry session exec <id>          # open it: opencode -s <id> / agy --conversation <id>
```

Map sessions to an agent and keep continuity across runtimes:

```bash
arferry agent create ferry-dev --session ses_daed8e46 --session 34b48908
arferry agent attach ferry-dev --session <id>          # add a hop
arferry agent handoff -C ferry-dev switch ses_daed8e46 # pick HEAD
arferry agent handoff -C ferry-dev status              # what is unseen
arferry agent handoff -C ferry-dev diff --stat         # how big
arferry agent handoff -C ferry-dev diff                # read it
arferry agent handoff -C ferry-dev commit              # accept: cursors advance
arferry agent handoff -C ferry-dev brief --out h.md    # markdown briefing
```

The round trip: work in one runtime, `commit`, then resume the other side and read its
`diff`. Only events the target has not seen are emitted; the native histories stay where
they are.

Ledger: `$XDG_DATA_HOME/arferry/ledger.db` (`ARFERRY_HOME` overrides it).

## Destructive by choice, never by default

Merging agents destroys the sources. Splitting them apart again is harder than merging,
and also destructive. Neither is a special case to be walled off — for someone who runs
long-lived agents, deletion is hygiene. A pile of half-abandoned sessions in OpenCode's
`/sessions` and in agy's `/resume` is clutter you end up maintaining forever, and it is
often the reason side structures like an agent index exist at all.

So destructive operations are normal operations here. What they are not is silent: each
one asks Y/N with no preselected answer, so the destructive path costs exactly one
keystroke and one moment of attention. A dry-run plan is always available.

## What it is not

- **Not a quota workaround.** It does not rotate accounts, automate logins, or scrape
  quotas. If your quota is gone, it is gone.

## Status

Early, pre-1.0. The CLI and the ledger schema can still change between releases; the
ledger is migrated automatically when arferry opens an older one.

## Versioning

Releases follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html), and notable
changes are recorded in [CHANGELOG.md](CHANGELOG.md) following
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). While the major version is `0`,
a minor release may change the CLI or the ledger schema; a patch release never
intentionally does.

## License

TBD.
