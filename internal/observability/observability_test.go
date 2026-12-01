package observability

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"strings"
	"testing"

	"github.com/stretchr/testify/assert"
	"go.opentelemetry.io/otel/codes"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/trace"
)

func TestTraceHandlerAddsTraceContext(t *testing.T) {
	provider := sdktrace.NewTracerProvider()
	t.Cleanup(func() {
		_ = provider.Shutdown(context.Background())
	})

	var buf bytes.Buffer
	handler := newTraceHandler(slog.NewJSONHandler(&buf, &slog.HandlerOptions{
		ReplaceAttr: replaceDatadogAttr,
	}))
	logger := slog.New(handler)

	ctx, span := provider.Tracer("test").Start(context.Background(), "span")
	defer span.End()

	logger.InfoContext(ctx, "hello world")

	output := buf.Bytes()
	spanCtx := trace.SpanContextFromContext(ctx)
	var record map[string]any
	assert.NoError(t, json.Unmarshal(output, &record))

	assert.Equal(t, "hello world", record["message"])
	assert.Equal(t, "info", record["status"])
	assert.Equal(t, spanCtx.TraceID().String(), record["dd.trace_id"])
	assert.Equal(t, spanCtx.SpanID().String(), record["dd.span_id"])
	assert.Contains(t, record, "timestamp")
}

func TestTraceHandlerWithoutTrace(t *testing.T) {
	var buf bytes.Buffer
	handler := newTraceHandler(slog.NewJSONHandler(&buf, &slog.HandlerOptions{
		ReplaceAttr: replaceDatadogAttr,
	}))
	logger := slog.New(handler)

	logger.InfoContext(context.Background(), "no trace")

	output := buf.Bytes()
	var record map[string]any
	assert.NoError(t, json.Unmarshal(output, &record))

	assert.Equal(t, "no trace", record["message"])
	assert.Equal(t, "info", record["status"])
	assert.NotContains(t, record, "dd.trace_id")
	assert.NotContains(t, record, "dd.span_id")
}

func TestSplitFailureAndLogTail(t *testing.T) {
	err := fmt.Errorf("sitespeed init container failed with exit code 137 (OOMKilled)%sfirst\nlast line", LogsMarker)
	cause, logs := SplitFailure(err)
	assert.Equal(t, "sitespeed init container failed with exit code 137 (OOMKilled)", cause)
	assert.Equal(t, "first\nlast line", logs)
	assert.Equal(t, "last line", LogTail(logs, len("last line")))

	cause, logs = SplitFailure(fmt.Errorf("timed out waiting for pod: context deadline exceeded"))
	assert.Equal(t, "timed out waiting for pod: context deadline exceeded", cause)
	assert.Empty(t, logs)
}

func TestFailSpanRecordsCauseAndLogTail(t *testing.T) {
	rec := &spanRecorder{}
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(rec))
	t.Cleanup(func() { _ = provider.Shutdown(context.Background()) })

	_, span := provider.Tracer("test").Start(context.Background(), "kubernetes.RunAnalysis")
	err := fmt.Errorf("sitespeed init container failed with exit code 137 (OOMKilled)%signored\nchrome: out of memory", LogsMarker)
	FailSpan(span, err, "")
	span.End()

	if len(rec.ended) != 1 {
		t.Fatalf("ended spans = %d", len(rec.ended))
	}
	ended := rec.ended[0]
	assert.Equal(t, codes.Error, ended.Status().Code)
	assert.Equal(t, "sitespeed init container failed with exit code 137 (OOMKilled)", ended.Status().Description)
	var gotLog string
	for _, attr := range ended.Attributes() {
		if attr.Key == "sitespeed.pod_log" {
			gotLog = attr.Value.AsString()
		}
	}
	assert.Equal(t, "ignored\nchrome: out of memory", gotLog)

	long := strings.Repeat("x", 3000) + "\nchrome: out of memory"
	assert.Equal(t, "chrome: out of memory", LogTail(long, 100))
}

type spanRecorder struct {
	ended []sdktrace.ReadOnlySpan
}

func (r *spanRecorder) OnStart(context.Context, sdktrace.ReadWriteSpan) {}

func (r *spanRecorder) OnEnd(span sdktrace.ReadOnlySpan) {
	r.ended = append(r.ended, span)
}

func (r *spanRecorder) Shutdown(context.Context) error { return nil }

func (r *spanRecorder) ForceFlush(context.Context) error { return nil }

func TestDatadogStatus(t *testing.T) {
	assert.Equal(t, "debug", datadogStatus(slog.AnyValue(slog.LevelDebug)))
	assert.Equal(t, "info", datadogStatus(slog.AnyValue(slog.LevelInfo)))
	assert.Equal(t, "warn", datadogStatus(slog.AnyValue(slog.LevelWarn)))
	assert.Equal(t, "error", datadogStatus(slog.AnyValue(slog.LevelError)))
}
