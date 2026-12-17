package cleanup

import (
	"context"
	"log/slog"
	"time"

	"github.com/shyim/sitespeed-api/internal/runner"
)

const (
	cleanupInterval = 5 * time.Minute
	orphanTimeout   = 30 * time.Second
)

// Start runs maintenance in the background so runner I/O cannot delay API startup.
func Start(ctx context.Context, r runner.Runner) {
	slog.Info("Cleanup scheduled", "interval", cleanupInterval)

	go func() {
		ticker := time.NewTicker(cleanupInterval)
		defer ticker.Stop()

		for ctx.Err() == nil {
			run(ctx, r)
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
		}
	}()
}

func run(ctx context.Context, r runner.Runner) {
	orphanCtx, cancel := context.WithTimeout(ctx, orphanTimeout)
	err := r.CleanupOrphaned(orphanCtx)
	cancel()
	if err != nil && ctx.Err() == nil {
		slog.Error("Orphaned cleanup failed", "error", err)
	}
	if ctx.Err() == nil {
		r.CleanupStaleResultDirs(10)
	}
}
