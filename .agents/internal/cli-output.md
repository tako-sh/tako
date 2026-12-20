# Tako CLI output

## Choose what to show

- Lead with the outcome. Name the app, server, or environment when it changes how someone should interpret the result.
- Use a short summary for one change, labeled values for one object, and a table for comparing several objects.
- For list and inspect commands, include the useful fields in JSON so scripts can act on the same information.
- Keep secrets out of summaries, progress messages, and diagnostics.

## Show meaningful progress

- Use a spinner for one slow operation. Keep routine preflight checks quiet unless they fail.
- Use a task tree when the steps are known up front and users benefit from seeing which ones finished.
- Group parallel work by target. Give each step a short verb phrase that still makes sense if it fails or gets cancelled.
- Report each outcome once. Add a final summary only when it gives the user new information.

## Ask for decisions

- Ask only for information the command needs. Offer a default when accepting it is safe.
- Before a destructive action, name the affected targets and explain what will be lost.
- If unattended execution needs an explicit choice, name the flag that supplies it.

## Write actionable messages

- Use concrete verbs such as `Set`, `Updated`, and `Remove`. Omit context already visible in the prompt or task.
- Reserve warnings for risks or degraded results. Use hints for optional next steps.
- On failure, identify the affected target, explain the cause when known, and give a specific recovery step when available.
- Keep URLs and suggested commands complete and copyable.

[Command policy](../../tako/src/command_policy.rs) defines per-command behavior.
[Ui](../../tako/src/context.rs) routes output and [tako-ui](../../tako-ui/src/lib.rs) renders it.
