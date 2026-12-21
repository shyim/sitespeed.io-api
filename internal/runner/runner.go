package runner

import (
	"context"
	"errors"

	"github.com/shyim/sitespeed-api/internal/models"
)

// ErrAnalysisInProgress is returned when an analysis for the requested id is
// already running. The in-flight run is left in place; callers must not
// replace its pod or container.
var ErrAnalysisInProgress = errors.New("analysis already in progress")

type Runner interface {
	RunAnalysis(ctx context.Context, id string, req models.ApiAnalyzeRequest) (resultDir string, err error)
	CleanupOrphaned(ctx context.Context) error
	CleanupStaleResultDirs(maxAgeMinutes int)
	Close() error
}
