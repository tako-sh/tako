package workflow

import (
	"context"
	"encoding/json"
	"math"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestWorkerRejectsInvalidConcurrency(t *testing.T) {
	for _, invalid := range []string{"0", "-1", "1.5", "2tasks", "4294967296"} {
		t.Setenv("TAKO_WORKER_CONCURRENCY", invalid)
		if err := RunWorker(context.Background()); err == nil || !strings.Contains(err.Error(), "TAKO_WORKER_CONCURRENCY") {
			t.Fatalf("concurrency %q: expected configuration error, got %v", invalid, err)
		}
	}
}

func TestWorkerConcurrencyFitsHostInt(t *testing.T) {
	const limit = min(math.MaxUint32, math.MaxInt)
	t.Setenv("TAKO_WORKER_CONCURRENCY", strconv.Itoa(limit))
	if got, err := parseWorkerConcurrency(); err != nil || got != limit {
		t.Fatalf("concurrency %d: got %d, %v", limit, got, err)
	}

	t.Setenv("TAKO_WORKER_CONCURRENCY", strconv.FormatUint(limit+1, 10))
	if _, err := parseWorkerConcurrency(); err == nil {
		t.Errorf("accepted concurrency above %d", limit)
	}
}

func TestWorkerHonorsConcurrencyAndDrains(t *testing.T) {
	t.Run("default", func(t *testing.T) { checkWorkerConcurrency(t, "", 10) })
	t.Run("override", func(t *testing.T) { checkWorkerConcurrency(t, "2", 2) })
}

func checkWorkerConcurrency(t *testing.T, raw string, limit int) {
	resetRegistry()
	s := startMockServer(t)
	t.Setenv("TAKO_INTERNAL_SOCKET", s.path)
	t.Setenv("TAKO_APP_NAME", "test-app")
	t.Setenv("TAKO_WORKER_CONCURRENCY", raw)
	started := make(chan struct{}, limit+1)
	release := make(chan struct{})
	defer close(release)
	RegisterWorkflow("work", func(_ *WorkflowContext, _ json.RawMessage) error {
		started <- struct{}{}
		<-release
		return nil
	})
	for range limit + 1 {
		s.seed("work", 3)
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- RunWorker(ctx) }()
	for range limit {
		select {
		case <-started:
		case <-time.After(3 * time.Second):
			t.Fatal("configured concurrent handlers did not start")
		}
	}
	select {
	case <-started:
		t.Fatal("worker exceeded configured concurrency")
	case <-time.After(50 * time.Millisecond):
	}
	cancel()
	select {
	case <-done:
		t.Fatal("worker returned before active handlers drained")
	case <-time.After(50 * time.Millisecond):
	}
	for range limit {
		release <- struct{}{}
	}
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("worker did not finish draining")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	completed, pending := 0, 0
	for _, task := range s.tasks {
		if task.Status == "succeeded" {
			completed++
		}
		if task.Status == "pending" {
			pending++
		}
	}
	if completed != limit || pending != 1 {
		t.Fatalf("drain: completed=%d pending=%d", completed, pending)
	}
}
