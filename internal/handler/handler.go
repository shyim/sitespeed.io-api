package handler

import (
	"archive/zip"
	"bytes"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"mime"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"

	"github.com/shyim/sitespeed-api/internal/models"
	"github.com/shyim/sitespeed-api/internal/observability"
	"github.com/shyim/sitespeed-api/internal/runner"
	"github.com/shyim/sitespeed-api/internal/storage"
	"github.com/shyim/sitespeed-api/internal/utils"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
)

type Handler struct {
	storage *storage.Service
	runner  runner.Runner

	// flights coalesces concurrent POST /api/result/{id} calls. The key is the
	// analysis id.
	flights sync.Map

	// onAnalysisJoin, when set, is called after a duplicate request attaches
	// to an in-flight analysis and before it waits for the result. Tests use
	// it as a barrier. Production leaves it nil.
	onAnalysisJoin func(id string)
}

// analysisFlight is one in-flight analysis. Duplicate requests with the same
// id and the same URLs and headers wait on done and replay the response
// instead of starting a second run.
type analysisFlight struct {
	req    models.ApiAnalyzeRequest
	done   chan struct{}
	status int
	header http.Header
	body   []byte
}

func NewHandler(storage *storage.Service, r runner.Runner) *Handler {
	return &Handler{storage: storage, runner: r}
}

func (h *Handler) AuthMiddleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if strings.HasPrefix(r.URL.Path, "/api") {
			authToken := os.Getenv("AUTH_TOKEN")
			if authToken != "" && subtle.ConstantTimeCompare([]byte(bearerToken(r)), []byte(authToken)) != 1 {
				http.Error(w, "Unauthorized", http.StatusUnauthorized)
				return
			}
		}
		next.ServeHTTP(w, r)
	})
}

func (h *Handler) HandleHealth(w http.ResponseWriter, _ *http.Request) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusOK)
	_ = json.NewEncoder(w).Encode(map[string]string{"status": "ok"})
}

func (h *Handler) HandleAnalyze(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	ctx, span := observability.Tracer("handler").Start(r.Context(), "handler.HandleAnalyze")
	defer span.End()
	r = r.WithContext(ctx)

	span.SetAttributes(attribute.String("analysis.id", id))

	if id == "" || strings.Contains(id, "..") || strings.Contains(id, "/") || strings.Contains(id, "\\") {
		span.SetStatus(codes.Error, "invalid analysis id")
		http.Error(w, "Invalid ID", http.StatusBadRequest)
		return
	}

	var req models.ApiAnalyzeRequest
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "invalid request body")
		http.Error(w, "Invalid Request Body", http.StatusBadRequest)
		return
	}
	span.SetAttributes(attribute.Int("analysis.url_count", len(req.URLs)))

	if len(req.URLs) == 0 || len(req.URLs) > 5 {
		span.SetStatus(codes.Error, "invalid url count")
		renderError(w, "URLs must be between 1 and 5 items", nil, http.StatusBadRequest)
		return
	}

	for _, u := range req.URLs {
		if _, err := url.ParseRequestURI(u); err != nil {
			span.RecordError(err)
			span.SetStatus(codes.Error, "invalid request url")
			renderError(w, fmt.Sprintf("Invalid URL: %s", u), nil, http.StatusBadRequest)
			return
		}
	}

	h.coalesceAnalyze(w, r, id, req)
}

// coalesceAnalyze runs one analysis per id. A second request with the same
// URLs and headers waits for that run and receives its response, so shopmon
// retries and overlapping jobs succeed without starting another pod. A
// different request is rejected with 409 and does not cancel the run.
func (h *Handler) coalesceAnalyze(w http.ResponseWriter, r *http.Request, id string, req models.ApiAnalyzeRequest) {
	for {
		flight := &analysisFlight{done: make(chan struct{}), req: req}
		actual, loaded := h.flights.LoadOrStore(id, flight)
		if !loaded {
			h.leadAnalysis(w, r, id, flight, req)
			return
		}

		existing := actual.(*analysisFlight)
		select {
		case <-existing.done:
			// The run finished between the duplicate arriving and attaching.
			// Drop the completed flight and start a fresh one.
			h.flights.CompareAndDelete(id, existing)
			continue
		default:
		}

		if !sameAnalyzeRequest(existing.req, req) {
			span := trace.SpanFromContext(r.Context())
			span.SetStatus(codes.Error, "analysis already in progress")
			renderError(w, "An analysis for this id is already running", nil, http.StatusConflict)
			return
		}

		span := trace.SpanFromContext(r.Context())
		span.SetAttributes(attribute.Bool("analysis.coalesced", true))
		observability.Printf(r.Context(), "Joining in-flight sitespeed analysis for %s", id)
		if h.onAnalysisJoin != nil {
			h.onAnalysisJoin(id)
		}

		select {
		case <-r.Context().Done():
			return
		case <-existing.done:
			if existing.status >= 400 {
				span.SetStatus(codes.Error, http.StatusText(existing.status))
			}
			writeCaptured(w, existing.status, existing.header, existing.body)
			return
		}
	}
}

func (h *Handler) leadAnalysis(w http.ResponseWriter, r *http.Request, id string, flight *analysisFlight, req models.ApiAnalyzeRequest) {
	rec := &responseCapture{}
	defer func() {
		flight.status, flight.header, flight.body = rec.snapshot()
		close(flight.done)
		h.flights.CompareAndDelete(id, flight)
	}()
	h.writeAnalyze(rec, r, id, req)
	status, header, body := rec.snapshot()
	writeCaptured(w, status, header, body)
}

func (h *Handler) writeAnalyze(w http.ResponseWriter, r *http.Request, id string, req models.ApiAnalyzeRequest) {
	ctx := r.Context()
	span := trace.SpanFromContext(ctx)

	observability.Printf(ctx, "Starting sitespeed analysis for %s with URLs: %v", id, req.URLs)

	resultDir, err := h.runner.RunAnalysis(ctx, id, req)
	if err != nil {
		if errors.Is(err, runner.ErrAnalysisInProgress) {
			span.SetStatus(codes.Error, "analysis already in progress")
			observability.Printf(ctx, "Analysis %s is already running; leaving it in place", id)
			renderError(w, "An analysis for this id is already running", nil, http.StatusConflict)
			return
		}
		observability.FailSpan(span, err, "")
		observability.LogFailure(ctx, err)
		cause, logs := observability.SplitFailure(err)
		details := observability.EnrichCause(cause, logs)
		if excerpt := observability.RelevantLogExcerpt(logs, 4096); excerpt != "" {
			details += "\nLogs:\n" + excerpt
		} else if logs != "" {
			details += "\nLogs:\n" + logs
		}
		renderError(w, "Failed to run sitespeed analysis", awsString(details), http.StatusInternalServerError)
		return
	}
	defer removeAllQuietly(resultDir)

	observability.Printf(ctx, "Sitespeed analysis completed for %s", id)

	tempPath := os.TempDir()

	pagesDir := filepath.Join(resultDir, "pages")
	pages, err := os.ReadDir(pagesDir)
	if err != nil || len(pages) == 0 {
		if err != nil {
			span.RecordError(err)
		}
		span.SetStatus(codes.Error, "web vital data not found")
		observability.Errorf(ctx, "Web vital data not found for %s: pages dir %s: %v", id, pagesDir, err)
		renderError(w, "Web vital data not found", awsString(fmt.Sprintf("pages directory missing or empty: %s", pagesDir)), http.StatusInternalServerError)
		return
	}

	// Find the first directory in pages
	var firstPage string
	for _, p := range pages {
		if p.IsDir() {
			firstPage = p.Name()
			break
		}
	}
	if firstPage == "" {
		span.SetStatus(codes.Error, "web vital page directory missing")
		observability.Errorf(ctx, "Web vital page directory missing for %s in %s", id, pagesDir)
		renderError(w, "Web vital data not found", awsString("no page directory in results"), http.StatusInternalServerError)
		return
	}

	webvitalDataPath := filepath.Join(resultDir, "data", "browsertime.summary-total.json")
	pagexrayDataPath := filepath.Join(resultDir, "data", "pagexray.summary-total.json")

	browsertimeFile, err := os.Open(webvitalDataPath)
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "web vital data missing")
		observability.Errorf(ctx, "Web vital data missing for %s: %v", id, err)
		renderError(w, "Web vital data not found", awsString(err.Error()), http.StatusInternalServerError)
		return
	}
	defer closeQuietly(browsertimeFile)

	var browsertimeData models.BrowserTime
	if err := json.NewDecoder(browsertimeFile).Decode(&browsertimeData); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to parse web vital data")
		renderError(w, "Failed to parse web vital data", nil, http.StatusInternalServerError)
		return
	}

	var pagexrayData models.PageXray
	if pagexrayFile, err := os.Open(pagexrayDataPath); err == nil {
		defer closeQuietly(pagexrayFile)
		if err := json.NewDecoder(pagexrayFile).Decode(&pagexrayData); err != nil {
			span.RecordError(err)
			observability.Errorf(ctx, "Failed to parse pagexray data: %v", err)
		}
	}

	screenshotPath := filepath.Join(resultDir, "pages", firstPage, "data", "screenshots", "1", "afterPageCompleteCheck.png")
	s3ScreenshotPath := fmt.Sprintf("results/%s/screenshot.png", id)

	if _, err := os.Stat(screenshotPath); err == nil {
		if err := h.storage.UploadFile(ctx, s3ScreenshotPath, screenshotPath); err != nil {
			span.RecordError(err)
			observability.Errorf(ctx, "Failed to upload screenshot: %v", err)
		}
	}

	zipPath := filepath.Join(tempPath, fmt.Sprintf("%s.zip", id))
	removeQuietly(zipPath) // Ensure it doesn't exist

	if err := utils.ZipDirectory(resultDir, zipPath); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to create result zip")
		renderError(w, "Failed to create zip", awsString(err.Error()), http.StatusInternalServerError)
		return
	}
	defer removeQuietly(zipPath)

	if err := h.storage.UploadFile(ctx, fmt.Sprintf("results/%s/result.zip", id), zipPath); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to upload result zip")
		renderError(w, "Failed to upload zip", awsString(err.Error()), http.StatusInternalServerError)
		return
	}

	// Clean cache if exists
	cacheZipPath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s.zip", id))
	removeQuietly(cacheZipPath)
	cacheScreenshotPath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s-screenshot.png", id))
	removeQuietly(cacheScreenshotPath)

	resp := models.AnalyzeResponse{}
	if browsertimeData.GoogleWebVitals != nil {
		if browsertimeData.GoogleWebVitals.Ttfb != nil {
			resp.Ttfb = browsertimeData.GoogleWebVitals.Ttfb.Median
		}
		if browsertimeData.GoogleWebVitals.LargestContentfulPaint != nil {
			resp.LargestContentfulPaint = browsertimeData.GoogleWebVitals.LargestContentfulPaint.Median
		}
		if browsertimeData.GoogleWebVitals.FirstContentfulPaint != nil {
			resp.FirstContentfulPaint = browsertimeData.GoogleWebVitals.FirstContentfulPaint.Median
		}
		if browsertimeData.GoogleWebVitals.CumulativeLayoutShift != nil {
			resp.CumulativeLayoutShift = browsertimeData.GoogleWebVitals.CumulativeLayoutShift.Median
		}
	}
	if browsertimeData.Timings != nil && browsertimeData.Timings.FullyLoaded != nil {
		resp.FullyLoaded = browsertimeData.Timings.FullyLoaded.Median
	}
	if pagexrayData.TransferSize != nil {
		resp.TransferSize = pagexrayData.TransferSize.Median
	}

	w.Header().Set("Content-Type", "application/json")
	if err := json.NewEncoder(w).Encode(resp); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to write response")
	}
}

func (h *Handler) HandleGetResult(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	path := r.PathValue("path")
	ctx, span := observability.Tracer("handler").Start(r.Context(), "handler.HandleGetResult")
	defer span.End()

	span.SetAttributes(attribute.String("analysis.id", id))

	if id == "" || strings.Contains(id, "..") || strings.Contains(id, "/") || strings.Contains(id, "\\") {
		span.SetStatus(codes.Error, "invalid analysis id")
		http.Error(w, "Invalid ID", http.StatusBadRequest)
		return
	}

	tempPath := os.TempDir()
	zipPath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s.zip", id))

	if _, err := os.Stat(zipPath); errors.Is(err, fs.ErrNotExist) {
		if err := os.MkdirAll(filepath.Dir(zipPath), 0755); err != nil {
			span.RecordError(err)
			span.SetStatus(codes.Error, "failed to create cache dir")
			http.Error(w, "Internal Server Error", http.StatusInternalServerError)
			return
		}
		err := h.storage.DownloadFile(ctx, fmt.Sprintf("results/%s/result.zip", id), zipPath)
		if err != nil {
			span.RecordError(err)
			span.SetStatus(codes.Error, "failed to download result zip")
			http.NotFound(w, r)
			return
		}
	}

	if path == "" {
		path = "index.html"
	}
	path = strings.ReplaceAll(path, "\\", "/")

	archive, err := zip.OpenReader(zipPath)
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to open result zip")
		http.NotFound(w, r)
		return
	}
	defer closeQuietly(archive)

	var file *zip.File
	for _, f := range archive.File {
		if f.Name == path {
			file = f
			break
		}
	}

	if file == nil && !strings.HasSuffix(path, "/") {
		// Try adding index.html
		indexPath := path + "/index.html"
		for _, f := range archive.File {
			if f.Name == indexPath {
				file = f
				break
			}
		}
	}

	if file == nil {
		http.NotFound(w, r)
		return
	}

	rc, err := file.Open()
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to open result file")
		http.Error(w, "Failed to open file", http.StatusInternalServerError)
		return
	}
	defer closeQuietly(rc)

	contentType := mime.TypeByExtension(filepath.Ext(file.Name))
	if contentType == "" {
		contentType = "application/octet-stream"
	}

	w.Header().Set("Content-Type", contentType)
	w.Header().Set("Cache-Control", "public, max-age=604800")
	w.Header().Set("Last-Modified", file.Modified.UTC().Format(http.TimeFormat))

	if _, err := io.Copy(w, rc); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to stream result file")
	}
}

func (h *Handler) HandleDeleteResult(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	ctx, span := observability.Tracer("handler").Start(r.Context(), "handler.HandleDeleteResult")
	defer span.End()

	span.SetAttributes(attribute.String("analysis.id", id))
	if id == "" || strings.Contains(id, "..") || strings.Contains(id, "/") || strings.Contains(id, "\\") {
		span.SetStatus(codes.Error, "invalid analysis id")
		http.Error(w, "Invalid ID", http.StatusBadRequest)
		return
	}

	if err := h.storage.DeleteFile(ctx, fmt.Sprintf("results/%s/result.zip", id)); err != nil {
		span.RecordError(err)
		observability.Errorf(ctx, "Failed to delete result zip for %s: %v", id, err)
	}
	if err := h.storage.DeleteFile(ctx, fmt.Sprintf("results/%s/screenshot.png", id)); err != nil {
		span.RecordError(err)
		observability.Errorf(ctx, "Failed to delete screenshot for %s: %v", id, err)
	}

	tempPath := os.TempDir()
	zipPath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s.zip", id))
	removeQuietly(zipPath)
	screenshotCachePath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s-screenshot.png", id))
	removeQuietly(screenshotCachePath)

	w.WriteHeader(http.StatusOK)
}

func (h *Handler) HandleGetScreenshot(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	ctx, span := observability.Tracer("handler").Start(r.Context(), "handler.HandleGetScreenshot")
	defer span.End()

	span.SetAttributes(attribute.String("analysis.id", id))
	if id == "" || strings.Contains(id, "..") || strings.Contains(id, "/") || strings.Contains(id, "\\") {
		span.SetStatus(codes.Error, "invalid analysis id")
		http.Error(w, "Invalid ID", http.StatusBadRequest)
		return
	}

	tempPath := os.TempDir()
	cachePath := filepath.Join(tempPath, "sitespeed-cache", fmt.Sprintf("%s-screenshot.png", id))

	if _, err := os.Stat(cachePath); errors.Is(err, fs.ErrNotExist) {
		if err := os.MkdirAll(filepath.Dir(cachePath), 0755); err != nil {
			span.RecordError(err)
			span.SetStatus(codes.Error, "failed to create cache dir")
			http.Error(w, "Internal Server Error", http.StatusInternalServerError)
			return
		}
		if err := h.storage.DownloadFile(ctx, fmt.Sprintf("results/%s/screenshot.png", id), cachePath); err != nil {
			span.RecordError(err)
			span.SetStatus(codes.Error, "failed to download screenshot")
			http.NotFound(w, r)
			return
		}
	}

	file, err := os.Open(cachePath)
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to open cached screenshot")
		http.NotFound(w, r)
		return
	}
	defer closeQuietly(file)

	stat, err := file.Stat()
	if err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to stat cached screenshot")
		http.Error(w, "Internal Server Error", http.StatusInternalServerError)
		return
	}

	w.Header().Set("Cache-Control", "public, max-age=604800")
	w.Header().Set("Content-Type", "image/png")
	w.Header().Set("Last-Modified", stat.ModTime().UTC().Format(http.TimeFormat))

	if _, err := io.Copy(w, file); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to stream screenshot")
	}
}

func sameAnalyzeRequest(a, b models.ApiAnalyzeRequest) bool {
	if len(a.URLs) != len(b.URLs) || len(a.Headers) != len(b.Headers) {
		return false
	}
	for i := range a.URLs {
		if a.URLs[i] != b.URLs[i] {
			return false
		}
	}
	for key, value := range a.Headers {
		if b.Headers[key] != value {
			return false
		}
	}
	return true
}

// responseCapture records a handler response so a duplicate request can replay
// it. It implements http.ResponseWriter.
type responseCapture struct {
	header http.Header
	status int
	body   bytes.Buffer
}

func (c *responseCapture) Header() http.Header {
	if c.header == nil {
		c.header = make(http.Header)
	}
	return c.header
}

func (c *responseCapture) WriteHeader(status int) {
	if c.status != 0 {
		return
	}
	c.status = status
}

func (c *responseCapture) Write(p []byte) (int, error) {
	if c.status == 0 {
		c.status = http.StatusOK
	}
	return c.body.Write(p)
}

// snapshot returns the recorded response. A handler that stopped before
// writing anything becomes a 500 so waiters do not replay an empty 200.
func (c *responseCapture) snapshot() (status int, header http.Header, body []byte) {
	if c.status == 0 {
		header = make(http.Header)
		header.Set("Content-Type", "application/json")
		return http.StatusInternalServerError, header, []byte(`{"error":"Failed to run sitespeed analysis"}`)
	}
	return c.status, c.Header().Clone(), append([]byte(nil), c.body.Bytes()...)
}

func writeCaptured(w http.ResponseWriter, status int, header http.Header, body []byte) {
	for key, values := range header {
		for _, value := range values {
			w.Header().Add(key, value)
		}
	}
	if status == 0 {
		status = http.StatusInternalServerError
	}
	w.WriteHeader(status)
	_, _ = w.Write(body)
}

func renderError(w http.ResponseWriter, msg string, details *string, status int) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(models.ErrorResponse{
		Error:   msg,
		Details: details,
	})
}

func awsString(v string) *string {
	return &v
}

// bearerToken returns the token from an "Authorization: Bearer <token>" header,
// or an empty string when the header is absent or not a bearer credential.
func bearerToken(r *http.Request) string {
	const prefix = "Bearer "
	header := r.Header.Get("Authorization")
	if !strings.HasPrefix(header, prefix) {
		return ""
	}
	return strings.TrimPrefix(header, prefix)
}

func closeQuietly(c io.Closer) {
	if c != nil {
		_ = c.Close()
	}
}

func removeQuietly(path string) {
	_ = os.Remove(path)
}

func removeAllQuietly(path string) {
	_ = os.RemoveAll(path)
}
