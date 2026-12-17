package cleanup

import (
	"context"
	"testing"
	"time"

	"github.com/shyim/sitespeed-api/internal/runner"
)

type blockingRunner struct {
	runner.Runner
	started chan<- context.Context
	stopped chan<- struct{}
}

func (r blockingRunner) CleanupOrphaned(ctx context.Context) error {
	r.started <- ctx
	<-ctx.Done()
	close(r.stopped)
	return ctx.Err()
}

func TestStartDoesNotWaitForOrphanCleanup(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	started := make(chan context.Context, 1)
	stopped := make(chan struct{})
	startReturned := make(chan struct{})
	go func() {
		Start(ctx, blockingRunner{started: started, stopped: stopped})
		close(startReturned)
	}()

	select {
	case cleanupCtx := <-started:
		if deadline, ok := cleanupCtx.Deadline(); !ok || time.Until(deadline) > orphanTimeout {
			t.Fatal("orphan cleanup must have a bounded deadline")
		}
	case <-time.After(2 * time.Second):
		t.Fatal("initial cleanup did not start")
	}

	select {
	case <-startReturned:
	case <-time.After(2 * time.Second):
		t.Fatal("Start blocked on orphan cleanup")
	}

	cancel()
	select {
	case <-stopped:
	case <-time.After(2 * time.Second):
		t.Fatal("canceling the parent did not interrupt orphan cleanup")
	}
}
