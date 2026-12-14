package workflow

import (
	"context"
	"encoding/json"
	"errors"
	"math"
	"strings"
	"testing"
	"time"
)

func checkpointAPI(t *testing.T, state map[string]any, failedStep string) (*StepAPI, *mockServer) {
	t.Helper()
	server := startMockServer(t)
	server.seed("checkpoint", 3)
	server.mu.Lock()
	server.saveFailures = map[string]int{failedStep: 1}
	server.mu.Unlock()
	client := NewClient(server.path, "test-app")
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	t.Cleanup(cancel)
	run, err := client.Claim(ctx, "worker", []string{"checkpoint"}, 30_000)
	if err != nil || run == nil {
		t.Fatalf("claim: %v, %v", run, err)
	}
	return &StepAPI{client: client, ctx: ctx, runID: run.ID, workerID: run.WorkerID, state: state}, server
}

// nextExecution models the handler running again over the same saved steps.
func nextExecution(api *StepAPI) *StepAPI {
	return &StepAPI{client: api.client, ctx: api.ctx, runID: api.runID, workerID: api.workerID, state: api.state}
}

func assertReuseError(t *testing.T, err error, name string) {
	t.Helper()
	var failed *failSignal
	if !errors.As(err, &failed) {
		t.Fatalf("expected a permanent failure for reused step %q, got %v", name, err)
	}
	message := failed.err.Error()
	for _, want := range []string{`"` + name + `"`, "unique within a run", `"` + name + `:1"`} {
		if !strings.Contains(message, want) {
			t.Fatalf("error %q does not mention %s", message, want)
		}
	}
}

func TestStepNameReusedWithinOneExecutionFails(t *testing.T) {
	api, _ := checkpointAPI(t, map[string]any{}, "")
	var processed []string
	process := func(item string) func() (any, error) {
		return func() (any, error) { processed = append(processed, item); return item, nil }
	}
	var got string
	if err := api.Run("process", &got, process("first")); err != nil || got != "first" {
		t.Fatalf("first use: %q, %v", got, err)
	}
	got = ""
	assertReuseError(t, api.Run("process", &got, process("second")), "process")
	if got != "" || len(processed) != 1 {
		t.Fatalf("reuse returned %q after running %v", got, processed)
	}
}

func TestReplayedStepReturnsItsResultOncePerExecution(t *testing.T) {
	api, _ := checkpointAPI(t, map[string]any{"charge": "receipt-1"}, "")
	calls := 0
	body := func() (any, error) { calls++; return "receipt-2", nil }
	for _, execution := range []*StepAPI{api, nextExecution(api)} {
		var got string
		if err := execution.Run("charge", &got, body); err != nil || got != "receipt-1" {
			t.Fatalf("replay: %q, %v", got, err)
		}
		assertReuseError(t, execution.Run("charge", &got, body), "charge")
	}
	if calls != 0 {
		t.Fatalf("replayed step executed %d times", calls)
	}
}

func TestRetryAdoptsPersistedCheckpointAndDeadlines(t *testing.T) {
	api, server := checkpointAPI(t, map[string]any{}, "")
	// A lost reply left these values on the server but out of the local cache.
	const receipt int64 = 9007199254740993
	deadline := time.Now().Add(time.Hour).UnixMilli()
	server.mu.Lock()
	server.tasks[api.runID].StepState = map[string]any{
		"charge":          receipt,
		"__sleep:pause":   map[string]any{"wakeAt": deadline},
		"__wait:approval": map[string]any{"timeoutAt": deadline},
	}
	server.mu.Unlock()

	for _, execution := range []*StepAPI{api, nextExecution(api)} {
		var got int64
		err := execution.Run("charge", &got, func() (any, error) { return 2, nil })
		if err != nil || got != receipt {
			t.Fatalf("charge returned %d, %v", got, err)
		}
		var deferred *deferSignal
		if err := execution.Sleep("pause", 0); !errors.As(err, &deferred) || deferred.wakeAt.UnixMilli() != deadline {
			t.Fatalf("expected to defer to the stored wake time, got %v", err)
		}
		at, err := execution.waitDeadline("approval", time.Minute)
		if err != nil || at.UnixMilli() != deadline {
			t.Fatalf("wait deadline = %v, %v", at, err)
		}
	}
}

func TestClaimReplaysExactCheckpointAndSleepDeadline(t *testing.T) {
	const wantID int64 = 9007199254740993
	wakeMs := time.Now().Add(time.Hour).UnixMilli()
	server := startMockServer(t)
	id := server.seed("checkpoint", 3)
	server.mu.Lock()
	server.tasks[id].StepState = map[string]any{
		"record":        map[string]any{"id": wantID},
		"__sleep:pause": map[string]any{"wakeAt": wakeMs},
	}
	server.mu.Unlock()

	client := NewClient(server.path, "test-app")
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	run, err := client.Claim(ctx, "worker", []string{"checkpoint"}, 30_000)
	if err != nil || run == nil {
		t.Fatalf("claim: %v, %v", run, err)
	}
	step := &StepAPI{client: client, ctx: ctx, runID: run.ID, workerID: run.WorkerID, state: run.StepState}
	var record struct{ ID int64 }
	if err := step.Run("record", &record, func() (any, error) {
		return nil, errors.New("replayed a completed step")
	}); err != nil || record.ID != wantID {
		t.Fatalf("replayed ID = %d, want %d, err = %v", record.ID, wantID, err)
	}
	var deferred *deferSignal
	if err := step.Sleep("pause", 0); !errors.As(err, &deferred) || deferred.wakeAt.UnixMilli() != wakeMs {
		t.Fatalf("expected to sleep until %d, got %v", wakeMs, err)
	}
}

func TestRunSleepAndWaitForShareOneStepNamespace(t *testing.T) {
	type use struct {
		kind string
		call func(*StepAPI) error
	}
	uses := []use{
		{"run", func(api *StepAPI) error {
			return api.Run("gate", nil, func() (any, error) { return "again", nil })
		}},
		{"sleep", func(api *StepAPI) error { return api.Sleep("gate", 0) }},
		{"waitFor", func(api *StepAPI) error { return api.WaitFor("gate", nil, 0) }},
	}
	for _, first := range uses {
		for _, second := range uses {
			t.Run(first.kind+" then "+second.kind, func(t *testing.T) {
				// State saved by an earlier execution lets every kind of first use return.
				state := map[string]any{"gate": float64(1)}
				if first.kind == "sleep" {
					state = map[string]any{"__sleep:gate": map[string]any{"wakeAt": float64(0)}, "gate": true}
				}
				api, server := checkpointAPI(t, state, "")
				if err := first.call(api); err != nil {
					t.Fatal(err)
				}
				assertReuseError(t, second.call(api), "gate")
				server.mu.Lock()
				defer server.mu.Unlock()
				if saved := len(server.tasks[api.runID].StepState); saved != 0 {
					t.Fatalf("reuse saved %d steps", saved)
				}
			})
		}
	}
}

func TestWaitThatParksDoesNotConsumeItsNameForTheNextExecution(t *testing.T) {
	api, _ := checkpointAPI(t, map[string]any{}, "")
	var parked *waitSignal
	if err := api.WaitFor("approval", nil, 0); !errors.As(err, &parked) {
		t.Fatalf("expected the run to park, got %v", err)
	}
	if parked.timeoutAt != nil {
		t.Fatalf("zero duration must wait indefinitely: %v", parked.timeoutAt)
	}
	api.state["approval"] = map[string]any{"approved": true}
	var decision struct {
		Approved bool `json:"approved"`
	}
	if err := nextExecution(api).WaitFor("approval", &decision, 0); err != nil || !decision.Approved {
		t.Fatalf("resume: %+v, %v", decision, err)
	}
}

func TestReusedStepNameKillsTheRunWithoutSpendingRetries(t *testing.T) {
	s := workerEnv(t)
	var processed []string
	RegisterWorkflow("batch", func(ctx *WorkflowContext, _ json.RawMessage) error {
		for _, item := range []string{"a", "b", "c"} {
			if err := ctx.Step.Run("process", nil, func() (any, error) {
				processed = append(processed, item)
				return item, nil
			}); err != nil {
				return err
			}
		}
		return nil
	})
	id := s.seed("batch", 5)
	runUntil(t, func() bool { return s.status(id) != "pending" && s.status(id) != "running" })

	s.mu.Lock()
	defer s.mu.Unlock()
	if task := s.tasks[id]; task.Status != "dead" || task.Attempts != 1 {
		t.Fatalf("status = %s after %d attempts", task.Status, task.Attempts)
	}
	if !strings.Contains(s.errors[id], `step name "process" was used more than once`) {
		t.Fatalf("stored error = %q", s.errors[id])
	}
	if len(processed) != 1 {
		t.Fatalf("processed = %v", processed)
	}
}

func TestReservedStepNameKillsTheRunWithoutRunningTheStep(t *testing.T) {
	s := workerEnv(t)
	ran := false
	RegisterWorkflow("reserved", func(ctx *WorkflowContext, _ json.RawMessage) error {
		return ctx.Step.Run("__wait:approval", nil, func() (any, error) {
			ran = true
			return nil, nil
		})
	})
	id := s.seed("reserved", 5)
	runUntil(t, func() bool { return s.status(id) != "pending" && s.status(id) != "running" })

	s.mu.Lock()
	defer s.mu.Unlock()
	if task := s.tasks[id]; task.Status != "dead" || task.Attempts != 1 {
		t.Fatalf("status = %s after %d attempts", task.Status, task.Attempts)
	}
	if !strings.Contains(s.errors[id], `step name "__wait:approval" starts with "__"`) {
		t.Fatalf("stored error = %q", s.errors[id])
	}
	if ran {
		t.Fatal("a reserved step name must not run its body")
	}
}

func TestStepCheckpointFailureDoesNotCacheSuccess(t *testing.T) {
	api, server := checkpointAPI(t, map[string]any{}, "charge")
	calls := 0
	body := func() (any, error) { calls++; return calls, nil }
	var result int
	if err := api.Run("charge", &result, body); err == nil {
		t.Fatal("expected checkpoint failure")
	}
	if _, ok := api.state["charge"]; ok {
		t.Fatal("failed checkpoint was cached")
	}
	for _, execution := range []*StepAPI{api, nextExecution(api)} {
		if err := execution.Run("charge", &result, body); err != nil {
			t.Fatal(err)
		}
		if result != 2 {
			t.Fatalf("result = %d", result)
		}
	}
	if calls != 2 {
		t.Fatalf("step executed %d times", calls)
	}
	server.mu.Lock()
	defer server.mu.Unlock()
	if server.tasks[api.runID].StepState["charge"] != float64(2) {
		t.Fatal("retry did not persist the result")
	}
}

func TestSleepCheckpointFailureDoesNotSkipPersistence(t *testing.T) {
	api, server := checkpointAPI(t, map[string]any{}, "__sleep:later")
	if err := api.Sleep("later", time.Minute); err == nil {
		t.Fatal("expected checkpoint failure")
	}
	if _, ok := api.state["__sleep:later"]; ok {
		t.Fatal("failed marker was cached")
	}
	var deferred *deferSignal
	if err := api.Sleep("later", time.Minute); !errors.As(err, &deferred) {
		t.Fatalf("expected defer, got %v", err)
	}
	server.mu.Lock()
	defer server.mu.Unlock()
	if _, ok := server.tasks[api.runID].StepState["__sleep:later"]; !ok {
		t.Fatal("retry did not persist sleep marker")
	}
}

func TestSleepCompletionCheckpointFailureIsRetried(t *testing.T) {
	for _, hydrated := range []bool{false, true} {
		t.Run(map[bool]string{false: "inline", true: "resumed"}[hydrated], func(t *testing.T) {
			state := map[string]any{}
			if hydrated {
				state["__sleep:pause"] = map[string]any{"wakeAt": float64(0)}
			}
			api, server := checkpointAPI(t, state, "pause")
			if err := api.Sleep("pause", 0); err == nil {
				t.Fatal("expected checkpoint failure")
			}
			if _, ok := state["pause"]; ok {
				t.Fatal("failed completion was cached")
			}
			if err := api.Sleep("pause", 0); err != nil {
				t.Fatal(err)
			}
			server.mu.Lock()
			defer server.mu.Unlock()
			if server.tasks[api.runID].StepState["pause"] != true {
				t.Fatal("retry did not persist completion")
			}
		})
	}
}

// Retries + 1 must not wrap to zero attempts, which skipped the step body and
// reported success without saving anything.
func TestMaxRetriesStillRunsTheStep(t *testing.T) {
	api, server := checkpointAPI(t, map[string]any{}, "")
	calls := 0
	var got string
	err := api.Run("charge", &got, func() (any, error) { calls++; return "receipt", nil },
		StepRunOpts{Retries: math.MaxUint32})
	if err != nil || calls != 1 || got != "receipt" {
		t.Fatalf("run: %q, %d calls, %v", got, calls, err)
	}
	if saved := server.find(api.runID).StepState["charge"]; saved != "receipt" {
		t.Fatalf("saved step: %v", saved)
	}
}
