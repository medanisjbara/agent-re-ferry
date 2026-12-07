# Agent ReFerry

Move an agent's continuity across runtimes.

```
arferry
```

An agent lives inside the runtime that started it. When it moves to another runtime — or
when quota runs out and it has to — it arrives with no memory of anything that happened
since it left. Agent ReFerry keeps a small local ledger of personas and their presence
in each runtime, so a persona can be linked, parked, resumed, and handed off with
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

## Destructive by choice, never by default

Merging personas destroys the sources. Splitting them apart again is harder than merging,
and also destructive. Neither is a special case to be walled off — for someone who runs
long-lived agents, deletion is hygiene. A pile of half-abandoned sessions in OpenCode's
`/sessions` and in agy's `/resume` is clutter you end up maintaining forever, and it is
often the reason side structures like an agent index exist at all.

So destructive operations are normal operations here. What they are not is silent: each
one asks Y/N with no preselected answer, so the destructive path costs exactly one
keystroke and one moment of attention.

## What it is not

- **Not a quota workaround.** It does not rotate accounts, automate logins, or scrape
  quotas. If your quota is gone, it is gone.

## Status

Design stage. Nothing installable yet, and no commands are implemented.

## License

TBD.
