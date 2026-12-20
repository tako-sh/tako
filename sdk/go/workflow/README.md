# Go workflow worker

This package is imported as `tako.sh/workflow`, replacing the previous
`github.com/tako-sh/tako/sdk/go` module. It provides workflow registration,
enqueue, signal, and worker APIs. The HTTP SDK lives in the parent module
`tako.sh`; use its `ListenAndServe`, `Listener`, and `GetSecret` helpers for
HTTP apps.

Register workflow handlers before calling `RunWorker(ctx)`. The worker reads
`TAKO_WORKER_CONCURRENCY` (default 10) and runs at most that many handlers
concurrently. Set it to a positive integer. Cancellation stops new claims
and waits for active handlers to finish. Heartbeats and completion RPCs
continue during this drain. Handlers must
eventually return for graceful shutdown to finish.

`TAKO_WORKER_IDLE_TIMEOUT_MS` applies only when there are no active handlers.
The idle interval starts again when the last handler finishes.

Handlers return an `error`. Call `ctx.SetResult(value)` to save a JSON-encodable
result when the handler returns nil; the last call wins and a run without a
result completes with null. `Result(ctx, name, id)` reads a run's current
status, result, and error once, and returns nil when the run is missing.

Step names must be unique within a run. `ctx.Step.Run`, `Sleep`, and `WaitFor`
share one namespace; using a name twice in one execution of a handler returns
an error that marks the run `dead` immediately instead of returning the first
result. Put an index or id in names used in loops.

The worker honors the attempt budget stored on each run. `Enqueue` stores a
`WithMaxAttempts` budget when the calling process registered the workflow and
`EnqueueOpts.MaxAttempts` is nil. Runs enqueued by another binary keep their
own stored budget (three attempts by default). `WithSchedule` registers the
`WithMaxAttempts` budget with the schedule, so scheduled runs get it too.

Run these tests from `sdk/go` with `go test ./workflow`. The concurrency and
drain test also supports `go test -race -run TestWorkerHonorsConcurrencyAndDrains`.

Supply `EnqueueOpts{ID: &id}` to use a caller-defined run ID. Repeating the ID
with the same workflow and payload reuses the retained run in any status;
different inputs conflict, and the error matches `ErrRunIDConflict` with
`errors.Is`. Server rejections are `*ServerError` values whose `Code` the
sentinels (`ErrRunNotOwned`, `ErrInvalidRequest`, `ErrUnavailable`, ...)
match. Omit `ID` to generate one. IDs are unique within
the app and environment, must contain 1–255 bytes with no NUL characters,
and remain reserved until history is deleted. Finished history defaults to
184 days; configure `[workflows].retention` or use `"forever"` to change it.
