// Package workflow provides workflow registration, enqueue, signals, and the
// worker runtime for Tako-deployed Go applications.
//
// All durable-run state is owned by tako-server. The SDK is a thin RPC
// client over a shared unix socket (path in TAKO_INTERNAL_SOCKET); every
// command carries the app name (TAKO_APP_NAME) so one socket handles
// every deployed app. The server owns the workflow queue in Limebase.
package workflow

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"time"
)

const (
	// WorkflowSocketEnv is the environment variable containing the shared internal RPC socket path.
	WorkflowSocketEnv = "TAKO_INTERNAL_SOCKET"
	// AppNameEnv is the environment variable containing the current Tako app name.
	AppNameEnv = "TAKO_APP_NAME"
	// ComposeServiceEnv is set by Tako on every Compose service with x-tako.
	ComposeServiceEnv = "TAKO_COMPOSE_SERVICE"
)

// EnqueueOpts controls per-enqueue behavior. Nil fields fall back to
// server-side defaults (runAt = now, maxAttempts = 3, no dedup).
type EnqueueOpts struct {
	// RunAt schedules the run for a future time. Nil means now.
	RunAt *time.Time
	// MaxAttempts is the total run-level attempt budget. Nil means the server default.
	MaxAttempts *uint32
	// ID identifies the run within the app and environment. Retained runs are reused
	// in any status when the workflow and payload match; different inputs conflict.
	ID *string
}

// EnqueueResult is the server's response.
type EnqueueResult struct {
	// ID is the workflow run id.
	ID string
	// Deduplicated is true when an existing run was reused for the enqueue request.
	Deduplicated bool
}

// Enqueue dispatches a run of the named workflow. When this process
// registered the workflow with WithMaxAttempts and opts.MaxAttempts is nil,
// the registered budget is stored on the run.
func Enqueue(ctx context.Context, name string, payload any, opts EnqueueOpts) (*EnqueueResult, error) {
	client, err := ClientFromEnv()
	if err != nil {
		return nil, err
	}
	if opts.MaxAttempts == nil {
		if registered := registeredMaxAttempts(name); registered != 0 {
			opts.MaxAttempts = &registered
		}
	}
	return client.Enqueue(ctx, name, payload, opts)
}

// Client is a thin RPC wrapper over the shared workflow socket. All
// outbound commands include the app name so one socket can route for many
// apps.
type Client struct {
	socketPath string
	app        string
}

// NewClient constructs a client rooted at the given socket path and app.
func NewClient(socketPath, app string) *Client {
	return &Client{socketPath: socketPath, app: app}
}

// ClientFromEnv reads TAKO_INTERNAL_SOCKET and TAKO_APP_NAME.
func ClientFromEnv() (*Client, error) {
	sock := os.Getenv(WorkflowSocketEnv)
	if sock == "" {
		// Tako marks every Compose x-tako service, but gives the runtime
		// only to sdk: true ones.
		if service := os.Getenv(ComposeServiceEnv); service != "" {
			return nil, fmt.Errorf("tako: this Compose service (%q) isn't marked `sdk: true` in x-tako, so it has no Tako runtime for workflows; add `sdk: true` to services.%s.x-tako in the Compose file", service, service)
		}
		return nil, errors.New("tako: " + WorkflowSocketEnv + " is not set")
	}
	app := os.Getenv(AppNameEnv)
	if app == "" {
		return nil, errors.New("tako: " + AppNameEnv + " is not set")
	}
	return NewClient(sock, app), nil
}

// Enqueue dispatches a run of the named workflow through this client.
func (c *Client) Enqueue(ctx context.Context, name string, payload any, opts EnqueueOpts) (*EnqueueResult, error) {
	cmd := map[string]any{
		"command": "enqueue_run",
		"app":     c.app,
		"name":    name,
		"payload": payload,
		"opts":    optsToWire(opts),
	}
	data, err := c.call(ctx, cmd)
	if err != nil {
		return nil, err
	}
	var ok struct {
		ID           string `json:"id"`
		Deduplicated bool   `json:"deduplicated"`
	}
	if err := json.Unmarshal(data, &ok); err != nil {
		return nil, fmt.Errorf("tako: parse enqueue response: %w", err)
	}
	return &EnqueueResult{ID: ok.ID, Deduplicated: ok.Deduplicated}, nil
}

// RegisterSchedules sends the list of cron schedules to the server.
func (c *Client) RegisterSchedules(ctx context.Context, schedules []ScheduleSpec) error {
	if schedules == nil {
		// The server requires a list: an empty one removes every schedule.
		schedules = []ScheduleSpec{}
	}
	command := map[string]any{
		"command":   "register_schedules",
		"app":       c.app,
		"schedules": schedules,
	}
	if build := os.Getenv("TAKO_BUILD"); build != "" {
		command["build"] = build
	}
	_, err := c.call(ctx, command)
	return err
}

// ScheduleSpec is one workflow+cron pair sent on worker startup.
type ScheduleSpec struct {
	// Name is the workflow name.
	Name string `json:"name"`
	// Cron is a 5-field cron expression.
	Cron string `json:"cron"`
	// MaxAttempts is the attempt budget of the runs this schedule creates.
	// Zero uses the server default.
	MaxAttempts uint32 `json:"max_attempts,omitempty"`
}

// Run is the server-returned run payload from ClaimRun.
type Run struct {
	// WorkerID is the opaque ownership identifier returned for this claim.
	// Echo it on every heartbeat, checkpoint, and lifecycle mutation.
	WorkerID string `json:"worker_id"`
	// ID is the workflow run id.
	ID string `json:"id"`
	// Name is the workflow name.
	Name string `json:"name"`
	// Payload is the raw JSON payload passed to the handler.
	Payload json.RawMessage `json:"payload"`
	// Status is the current run status.
	Status string `json:"status"`
	// Attempts is the number of attempts already made.
	Attempts uint32 `json:"attempts"`
	// MaxAttempts is the total run-level attempt budget.
	MaxAttempts uint32 `json:"max_attempts"`
	// RunAtMs is the scheduled run time in Unix milliseconds.
	RunAtMs int64 `json:"run_at_ms"`
	// StepState contains persisted step results. JSON numbers are json.Number.
	StepState map[string]any `json:"step_state"`
}

// Claim atomically claims the oldest eligible run and bumps attempts.
// Returns nil when nothing is due.
func (c *Client) Claim(ctx context.Context, workerID string, names []string, leaseMs uint64) (*Run, error) {
	data, err := c.call(ctx, map[string]any{
		"command":   "claim_run",
		"app":       c.app,
		"worker_id": workerID,
		"names":     names,
		"lease_ms":  leaseMs,
	})
	if err != nil {
		return nil, err
	}
	if len(data) == 0 || string(data) == "null" {
		return nil, nil
	}
	var t Run
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	if err := decoder.Decode(&t); err != nil {
		return nil, fmt.Errorf("tako: parse run: %w", err)
	}
	if t.StepState == nil {
		t.StepState = map[string]any{}
	}
	return &t, nil
}

// Heartbeat extends the lease on a running run. `workerId` must match the
// ownership identifier returned in Run.WorkerID; if the lease was reclaimed by another
// worker, the call returns an error.
func (c *Client) Heartbeat(ctx context.Context, id, workerID string, leaseMs uint64) error {
	return c.workerWrite(ctx, map[string]any{
		"command":   "heartbeat_run",
		"app":       c.app,
		"id":        id,
		"worker_id": workerID,
		"lease_ms":  leaseMs,
	})
}

// SaveStep persists a single completed step result and returns the stored
// result. Guarded by `workerId` so a stale worker (past its lease) can't
// scribble into a different worker's run. First-write-wins on
// (run_id, step_name): a duplicate save after a lost reply returns the
// earlier value, which the caller must adopt instead of its own.
func (c *Client) SaveStep(ctx context.Context, id, workerID, stepName string, result any) (json.RawMessage, error) {
	data, err := c.workerData(ctx, map[string]any{
		"command":   "save_step",
		"app":       c.app,
		"id":        id,
		"worker_id": workerID,
		"step_name": stepName,
		"result":    result,
	})
	if err != nil {
		return nil, err
	}
	var out struct {
		Result json.RawMessage `json:"result"`
	}
	if err := json.Unmarshal(data, &out); err != nil {
		return nil, fmt.Errorf("tako: parse save_step response: %w", err)
	}
	if out.Result == nil {
		return nil, errors.New("tako: save_step response has no result")
	}
	return out.Result, nil
}

// Complete marks the run succeeded and saves result (any JSON-encodable
// value; nil saves null) as its retained outcome. Guarded by `workerId`.
func (c *Client) Complete(ctx context.Context, id, workerID string, result any) error {
	return c.workerWrite(ctx, map[string]any{
		"command":   "complete_run",
		"result":    result,
		"app":       c.app,
		"id":        id,
		"worker_id": workerID,
	})
}

// RunResult is the retained outcome of a workflow run.
type RunResult struct {
	// Status is pending, running, succeeded, cancelled, or dead.
	Status string `json:"status"`
	// Result is the JSON value the handler set; null until the run succeeds.
	Result json.RawMessage `json:"result"`
	// Error is the stored failure or cancellation reason, if any.
	Error string `json:"error"`
}

// Result reads the current outcome of a run owned by the named workflow.
// It returns nil when the run does not exist or is no longer retained.
// It does not wait: poll pending and running runs with your own deadline.
func (c *Client) Result(ctx context.Context, name, id string) (*RunResult, error) {
	data, err := c.call(ctx, map[string]any{
		"command": "get_run_result",
		"app":     c.app,
		"name":    name,
		"id":      id,
	})
	if err != nil {
		return nil, err
	}
	if len(data) == 0 || string(data) == "null" {
		return nil, nil
	}
	var state RunResult
	if err := json.Unmarshal(data, &state); err != nil {
		return nil, fmt.Errorf("tako: parse run result: %w", err)
	}
	return &state, nil
}

// Result is a top-level convenience that uses the client from env.
func Result(ctx context.Context, name, id string) (*RunResult, error) {
	c, err := ClientFromEnv()
	if err != nil {
		return nil, err
	}
	return c.Result(ctx, name, id)
}

// Cancel ends the run cleanly as `cancelled` (no retries). Guarded.
func (c *Client) Cancel(ctx context.Context, id, workerID string, reason *string) error {
	body := map[string]any{
		"command":   "cancel_run",
		"app":       c.app,
		"id":        id,
		"worker_id": workerID,
		"reason":    nil,
	}
	if reason != nil {
		body["reason"] = *reason
	}
	return c.workerWrite(ctx, body)
}

// Defer parks the run for later. nil wakeAt = parked indefinitely.
// Does not consume retry budget. Guarded by `workerId`.
func (c *Client) Defer(ctx context.Context, id, workerID string, wakeAt *time.Time) error {
	body := map[string]any{
		"command":    "defer_run",
		"app":        c.app,
		"id":         id,
		"worker_id":  workerID,
		"wake_at_ms": nil,
	}
	if wakeAt != nil {
		body["wake_at_ms"] = wakeAt.UnixMilli()
	}
	return c.workerWrite(ctx, body)
}

// WaitForEvent parks the run on a named event. Resumes when a matching
// Signal arrives or timeoutAt elapses. Guarded by `workerId`. When the run
// already holds a signal sent with SignalRun for eventName, the server uses
// it as the step result and makes the run due at once instead of parking it.
func (c *Client) WaitForEvent(
	ctx context.Context, id, workerID, stepName, eventName string, timeoutAt *time.Time,
) error {
	body := map[string]any{
		"command":       "wait_for_event",
		"app":           c.app,
		"id":            id,
		"worker_id":     workerID,
		"step_name":     stepName,
		"event_name":    eventName,
		"timeout_at_ms": nil,
	}
	if timeoutAt != nil {
		body["timeout_at_ms"] = timeoutAt.UnixMilli()
	}
	return c.workerWrite(ctx, body)
}

// Signal delivers an event payload, waking every parked WaitForEvent with
// matching name. Returns the number of runs woken.
func (c *Client) Signal(ctx context.Context, eventName string, payload any) (uint64, error) {
	data, err := c.call(ctx, map[string]any{
		"command":    "signal",
		"app":        c.app,
		"event_name": eventName,
		"payload":    payload,
	})
	if err != nil {
		return 0, err
	}
	var resp struct {
		Woken uint64 `json:"woken"`
	}
	if err := json.Unmarshal(data, &resp); err != nil {
		return 0, fmt.Errorf("tako: parse signal response: %w", err)
	}
	return resp.Woken, nil
}

// Signal is a top-level convenience that uses the client from env.
func Signal(ctx context.Context, eventName string, payload any) (uint64, error) {
	c, err := ClientFromEnv()
	if err != nil {
		return 0, err
	}
	return c.Signal(ctx, eventName, payload)
}

// SignalRunStatus is what a signal addressed to one run did with its payload.
type SignalRunStatus string

const (
	// SignalDelivered: the run was waiting for the event and was woken with it.
	SignalDelivered SignalRunStatus = "delivered"
	// SignalBuffered: the run is not waiting for the event yet; the payload is
	// kept and its WaitFor for that name returns it.
	SignalBuffered SignalRunStatus = "buffered"
	// SignalDuplicate: the run already holds a value for this name; the first one wins.
	SignalDuplicate SignalRunStatus = "duplicate"
	// SignalFinished: the run has finished; nothing was stored.
	SignalFinished SignalRunStatus = "finished"
	// SignalMissing: no retained run has this ID; nothing was stored.
	SignalMissing SignalRunStatus = "missing"
)

// SignalRun delivers an event payload to one run. A run waiting on WaitFor
// with eventName is woken with it. A run that has not reached that wait yet
// keeps the payload, and the wait returns it at once, so a signal that
// arrives early is not lost. The first payload for an event name wins.
// A run whose inbox already holds 1,000 unconsumed signals or 8 MiB of them
// rejects the signal with an error matching ErrSignalInboxFull.
func (c *Client) SignalRun(
	ctx context.Context, runID, eventName string, payload any,
) (SignalRunStatus, error) {
	data, err := c.call(ctx, map[string]any{
		"command":    "signal",
		"app":        c.app,
		"event_name": eventName,
		"payload":    payload,
		"run_id":     runID,
	})
	if err != nil {
		return "", err
	}
	var resp struct {
		Status SignalRunStatus `json:"status"`
	}
	if err := json.Unmarshal(data, &resp); err != nil {
		return "", fmt.Errorf("tako: parse signal response: %w", err)
	}
	switch resp.Status {
	case SignalDelivered, SignalBuffered, SignalDuplicate, SignalFinished, SignalMissing:
		return resp.Status, nil
	}
	return "", fmt.Errorf("tako: unknown signal status %q", resp.Status)
}

// SignalRun is a top-level convenience that uses the client from env.
func SignalRun(ctx context.Context, runID, eventName string, payload any) (SignalRunStatus, error) {
	c, err := ClientFromEnv()
	if err != nil {
		return "", err
	}
	return c.SignalRun(ctx, runID, eventName, payload)
}

// Fail records a failure. When finalize is true the run becomes dead;
// otherwise it goes back to pending with nextRunAt as its new run_at.
// Guarded by `workerId`.
func (c *Client) Fail(
	ctx context.Context, id, workerID, errMsg string, nextRunAt *time.Time, finalize bool,
) error {
	body := map[string]any{
		"command":   "fail_run",
		"app":       c.app,
		"id":        id,
		"worker_id": workerID,
		"error":     errMsg,
		"finalize":  finalize,
	}
	if nextRunAt != nil {
		body["next_run_at_ms"] = nextRunAt.UnixMilli()
	} else {
		body["next_run_at_ms"] = nil
	}
	return c.workerWrite(ctx, body)
}

func optsToWire(o EnqueueOpts) map[string]any {
	w := map[string]any{}
	if o.RunAt != nil {
		w["run_at_ms"] = o.RunAt.UnixMilli()
	}
	if o.MaxAttempts != nil {
		w["max_attempts"] = *o.MaxAttempts
	}
	if o.ID != nil {
		w["id"] = *o.ID
	}
	return w
}

type wireResponse struct {
	Status  string          `json:"status"`
	Data    json.RawMessage `json:"data,omitempty"`
	Message string          `json:"message,omitempty"`
	Code    string          `json:"code,omitempty"`
}

func (c *Client) call(ctx context.Context, cmd map[string]any) (json.RawMessage, error) {
	d := net.Dialer{Timeout: 5 * time.Second}
	conn, err := d.DialContext(ctx, "unix", c.socketPath)
	if err != nil {
		return nil, fmt.Errorf("tako: dial workflow socket: %w", err)
	}
	defer conn.Close()
	if deadline, ok := ctx.Deadline(); ok {
		_ = conn.SetDeadline(deadline)
	} else {
		_ = conn.SetDeadline(time.Now().Add(30 * time.Second))
	}

	body, err := json.Marshal(cmd)
	if err != nil {
		return nil, fmt.Errorf("tako: marshal: %w", err)
	}
	body = append(body, '\n')
	if _, err := conn.Write(body); err != nil {
		return nil, fmt.Errorf("tako: write: %w", err)
	}

	r := bufio.NewReader(conn)
	line, err := r.ReadBytes('\n')
	if err != nil {
		return nil, fmt.Errorf("tako: read: %w", err)
	}
	var resp wireResponse
	if err := json.Unmarshal(line, &resp); err != nil {
		return nil, fmt.Errorf("tako: parse response: %w", err)
	}
	if resp.Status != "ok" {
		msg := resp.Message
		if msg == "" {
			msg = "rpc failed"
		}
		return nil, &ServerError{Code: resp.Code, Message: msg}
	}
	return resp.Data, nil
}

// workerWrite sends a write only the run's current claim may make. Only its
// run_not_owned rejection means the claim lost the run: the same code on any
// other reply, or that text in any message, does not.
func (c *Client) workerWrite(ctx context.Context, cmd map[string]any) error {
	_, err := c.workerData(ctx, cmd)
	return err
}

// workerData is workerWrite for commands whose reply data the caller needs.
func (c *Client) workerData(ctx context.Context, cmd map[string]any) (json.RawMessage, error) {
	data, err := c.call(ctx, cmd)
	if errors.Is(err, ErrRunNotOwned) {
		return nil, &staleOwnerError{message: err.Error(), err: err}
	}
	return data, err
}

// staleOwnerError reports a worker write rejected because the claim no
// longer owns the run: an operator cancelled it, or its lease expired and the
// run was reclaimed. Retrying cannot succeed; the attempt must stop.
type staleOwnerError struct {
	message string
	// err is the server's rejection, when the server reported it.
	err error
}

func (e *staleOwnerError) Error() string { return e.message }

func (e *staleOwnerError) Unwrap() error { return e.err }

func isStaleOwner(err error) bool {
	var stale *staleOwnerError
	return errors.As(err, &stale)
}
