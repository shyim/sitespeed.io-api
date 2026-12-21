package handler

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/shyim/sitespeed-api/internal/models"
	"github.com/shyim/sitespeed-api/internal/storage"
	"github.com/shyim/sitespeed-api/internal/testhelper"
)

// stubRunner is a runner.Runner whose RunAnalysis is supplied by the test.
type stubRunner struct {
	run func(ctx context.Context, id string, req models.ApiAnalyzeRequest) (string, error)
}

func (s stubRunner) RunAnalysis(ctx context.Context, id string, req models.ApiAnalyzeRequest) (string, error) {
	return s.run(ctx, id, req)
}

func (s stubRunner) CleanupOrphaned(context.Context) error { return nil }
func (s stubRunner) CleanupStaleResultDirs(int)            {}
func (s stubRunner) Close() error                          { return nil }

func newCoalesceServer(t *testing.T, run func(context.Context, string, models.ApiAnalyzeRequest) (string, error)) (*Handler, *httptest.Server) {
	t.Helper()
	ctx := context.Background()
	cfg := testhelper.StartS3Mock(t, ctx)
	svc, err := storage.NewServiceWithConfig(ctx, cfg)
	if err != nil {
		t.Fatalf("storage: %v", err)
	}
	h := NewHandler(svc, stubRunner{run: run})
	mux := http.NewServeMux()
	mux.HandleFunc("POST /api/result/{id}", h.HandleAnalyze)
	srv := httptest.NewUnstartedServer(h.AuthMiddleware(mux))
	t.Cleanup(srv.Close)
	return h, srv
}

func postAnalyze(ctx context.Context, baseURL, id, body string) (int, string, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, baseURL+"/api/result/"+id, strings.NewReader(body))
	if err != nil {
		return 0, "", err
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return 0, "", err
	}
	defer func() { _ = resp.Body.Close() }()
	raw, err := io.ReadAll(resp.Body)
	return resp.StatusCode, string(raw), err
}

func makeFakeResult() (string, error) {
	dir, err := os.MkdirTemp("", "sitespeed-coalesce-")
	if err != nil {
		return "", err
	}
	if err := populateFakeResult(dir); err != nil {
		_ = os.RemoveAll(dir)
		return "", err
	}
	return dir, nil
}

func populateFakeResult(dir string) error {
	screenshotDir := filepath.Join(dir, "pages", "example_com", "data", "screenshots", "1")
	if err := os.MkdirAll(screenshotDir, 0o755); err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(screenshotDir, "afterPageCompleteCheck.png"), []byte("fake-png"), 0o644); err != nil {
		return err
	}
	dataDir := filepath.Join(dir, "data")
	if err := os.MkdirAll(dataDir, 0o755); err != nil {
		return err
	}
	browsertime := models.BrowserTime{
		GoogleWebVitals: &models.GoogleWebVitals{
			Ttfb:                   &models.Metric{Median: 123.45},
			LargestContentfulPaint: &models.Metric{Median: 1200.5},
			FirstContentfulPaint:   &models.Metric{Median: 800.3},
			CumulativeLayoutShift:  &models.Metric{Median: 0.05},
		},
		Timings: &models.Timings{FullyLoaded: &models.Metric{Median: 2567.89}},
	}
	bt, err := json.Marshal(browsertime)
	if err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(dataDir, "browsertime.summary-total.json"), bt, 0o644); err != nil {
		return err
	}
	pagexray, err := json.Marshal(models.PageXray{TransferSize: &models.Metric{Median: 524288}})
	if err != nil {
		return err
	}
	if err := os.WriteFile(filepath.Join(dataDir, "pagexray.summary-total.json"), pagexray, 0o644); err != nil {
		return err
	}
	return os.WriteFile(filepath.Join(dir, "index.html"), []byte("<html></html>"), 0o644)
}

// TestConcurrentSameIDJoinsInFlightAnalysis is the regression for shopmon
// calling POST /api/result/{id} again while that id is still running. Both
// callers must succeed from the single in-flight run, and the runner must be
// invoked once so the running analysis is not cancelled and replaced.
func TestConcurrentSameIDJoinsInFlightAnalysis(t *testing.T) {
	const id = "shopmon-prod-environment-1704"
	const body = `{"urls":["https://example.com"],"headers":{"X-Shop":"1"}}`

	release := make(chan struct{})
	entered := make(chan struct{})
	joined := make(chan struct{})
	var calls atomic.Int32
	var joins atomic.Int32

	h, srv := newCoalesceServer(t, func(ctx context.Context, gotID string, _ models.ApiAnalyzeRequest) (string, error) {
		if gotID != id {
			return "", os.ErrInvalid
		}
		if calls.Add(1) == 1 {
			close(entered)
			select {
			case <-ctx.Done():
				return "", ctx.Err()
			case <-release:
			}
		}
		return makeFakeResult()
	})
	h.onAnalysisJoin = func(got string) {
		if joins.Add(1) == 2 {
			close(joined)
		}
	}
	srv.Start()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	type outcome struct {
		status int
		body   string
		err    error
	}
	outcomes := make(chan outcome, 3)
	start := func() {
		status, raw, err := postAnalyze(ctx, srv.URL, id, body)
		outcomes <- outcome{status: status, body: raw, err: err}
	}

	go start()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("in-flight analysis did not start")
	}
	go start()
	go start()
	select {
	case <-joined:
	case <-ctx.Done():
		t.Fatal("duplicate requests did not join the in-flight analysis")
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("runner calls while the first analysis was still running = %d, want 1", got)
	}

	close(release)
	var bodies []string
	for i := 0; i < 3; i++ {
		got := <-outcomes
		if got.err != nil {
			t.Fatalf("request failed: %v", got.err)
		}
		if got.status != http.StatusOK {
			t.Fatalf("status = %d, body %s", got.status, got.body)
		}
		bodies = append(bodies, got.body)
	}
	if bodies[0] == "" || bodies[0] != bodies[1] || bodies[1] != bodies[2] {
		t.Fatalf("callers did not receive the same result: %#v", bodies)
	}
	var parsed models.AnalyzeResponse
	if err := json.Unmarshal([]byte(bodies[0]), &parsed); err != nil {
		t.Fatalf("decode result: %v", err)
	}
	if parsed.Ttfb != 123.45 || parsed.TransferSize != 524288 {
		t.Fatalf("result = %+v", parsed)
	}

	// Once the flight has finished, a later request for the same id starts a
	// new analysis instead of replaying the previous response.
	status, raw, err := postAnalyze(ctx, srv.URL, id, body)
	if err != nil {
		t.Fatalf("follow-up request: %v", err)
	}
	if status != http.StatusOK {
		t.Fatalf("follow-up status = %d, body %s", status, raw)
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("runner calls after the in-flight analysis finished = %d, want 2", got)
	}
}

func TestConcurrentSameIDSharesRunFailure(t *testing.T) {
	const id = "shopmon-prod-environment-164"
	const body = `{"urls":["https://example.com"]}`

	release := make(chan struct{})
	entered := make(chan struct{})
	joined := make(chan struct{})
	var calls atomic.Int32

	h, srv := newCoalesceServer(t, func(ctx context.Context, _ string, _ models.ApiAnalyzeRequest) (string, error) {
		if calls.Add(1) == 1 {
			close(entered)
			select {
			case <-ctx.Done():
				return "", ctx.Err()
			case <-release:
			}
		}
		return "", os.ErrInvalid
	})
	h.onAnalysisJoin = func(string) { close(joined) }
	srv.Start()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	type outcome struct {
		status int
		body   string
		err    error
	}
	outcomes := make(chan outcome, 2)
	start := func() {
		status, raw, err := postAnalyze(ctx, srv.URL, id, body)
		outcomes <- outcome{status: status, body: raw, err: err}
	}
	go start()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("in-flight analysis did not start")
	}
	go start()
	select {
	case <-joined:
	case <-ctx.Done():
		t.Fatal("duplicate request did not join")
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("runner calls = %d, want 1", got)
	}
	close(release)

	var bodies []string
	for i := 0; i < 2; i++ {
		got := <-outcomes
		if got.err != nil {
			t.Fatalf("request failed: %v", got.err)
		}
		if got.status != http.StatusInternalServerError {
			t.Fatalf("status = %d, body %s", got.status, got.body)
		}
		bodies = append(bodies, got.body)
	}
	if bodies[0] == "" || bodies[0] != bodies[1] {
		t.Fatalf("callers did not share the failure: %#v", bodies)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("runner calls after failure = %d, want 1", got)
	}
}

func TestConcurrentDifferentRequestDoesNotCancelInFlight(t *testing.T) {
	const id = "shopmon-prod-environment-286"

	release := make(chan struct{})
	entered := make(chan struct{})
	var calls atomic.Int32
	var leaderStatus int
	var leaderBody string

	_, srv := newCoalesceServer(t, func(ctx context.Context, _ string, _ models.ApiAnalyzeRequest) (string, error) {
		if calls.Add(1) == 1 {
			close(entered)
			select {
			case <-ctx.Done():
				return "", ctx.Err()
			case <-release:
			}
		}
		return makeFakeResult()
	})
	srv.Start()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	leaderDone := make(chan struct{})
	go func() {
		defer close(leaderDone)
		leaderStatus, leaderBody, _ = postAnalyze(ctx, srv.URL, id, `{"urls":["https://shop.example"]}`)
	}()
	select {
	case <-entered:
	case <-ctx.Done():
		t.Fatal("in-flight analysis did not start")
	}

	status, raw, err := postAnalyze(ctx, srv.URL, id, `{"urls":["https://other.example"]}`)
	if err != nil {
		t.Fatalf("different request: %v", err)
	}
	if status != http.StatusConflict {
		t.Fatalf("different request status = %d, body %s", status, raw)
	}
	if !strings.Contains(raw, "already running") {
		t.Fatalf("conflict body = %s", raw)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("runner calls = %d, want 1", got)
	}

	close(release)
	select {
	case <-leaderDone:
	case <-ctx.Done():
		t.Fatal("in-flight analysis did not finish")
	}
	if leaderStatus != http.StatusOK {
		t.Fatalf("leader status = %d, body %s", leaderStatus, leaderBody)
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("runner calls after the different request = %d, want 1", got)
	}
}

func TestConcurrentDifferentIDsBothRun(t *testing.T) {
	release := make(chan struct{})
	started := make(chan string, 2)
	var calls atomic.Int32

	_, srv := newCoalesceServer(t, func(ctx context.Context, id string, _ models.ApiAnalyzeRequest) (string, error) {
		calls.Add(1)
		started <- id
		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-release:
		}
		return makeFakeResult()
	})
	srv.Start()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	const body = `{"urls":["https://example.com"]}`
	var wg sync.WaitGroup
	wg.Add(2)
	for _, id := range []string{"shopmon-prod-environment-1", "shopmon-prod-environment-2"} {
		go func(id string) {
			defer wg.Done()
			status, raw, err := postAnalyze(ctx, srv.URL, id, body)
			if err != nil {
				t.Errorf("%s: %v", id, err)
				return
			}
			if status != http.StatusOK {
				t.Errorf("%s: status = %d, body %s", id, status, raw)
			}
		}(id)
	}

	seen := map[string]bool{}
	for len(seen) < 2 {
		select {
		case id := <-started:
			seen[id] = true
		case <-ctx.Done():
			t.Fatal("timed out waiting for both ids to start")
		}
	}
	if got := calls.Load(); got != 2 {
		t.Fatalf("runner calls = %d, want 2", got)
	}
	close(release)
	wg.Wait()
}
