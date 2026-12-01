package observability

import (
	"context"
	"errors"
	"log/slog"
	"strings"

	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
)

const (
	// LogsMarker separates an analysis failure cause from the pod or container
	// log tail appended to the returned error.
	LogsMarker    = "\nLogs:\n"
	logTailLimit  = 2048
	statusLimit   = 512
	podLogAttrKey = "sitespeed.pod_log"
)

// FailSpan records err on span using the failure cause as the status, and
// attaches a tail of the sitespeed pod or container logs. Datadog shows the
// status description as the error message, so a generic status hides the exit
// code and the log line that explains the crash.
func FailSpan(span trace.Span, err error, logs string) {
	if span == nil || err == nil {
		return
	}
	cause, embedded := SplitFailure(err)
	if logs == "" {
		logs = embedded
	}
	span.RecordError(errors.New(cause))
	if tail := LogTail(logs, logTailLimit); tail != "" {
		span.SetAttributes(attribute.String(podLogAttrKey, tail))
	}
	span.SetStatus(codes.Error, cause)
}

// LogFailure writes one error log whose message is the cause. The log tail is
// a structured attribute so pattern grouping stays on the exit code or reason.
func LogFailure(ctx context.Context, err error) {
	if err == nil {
		return
	}
	cause, logs := SplitFailure(err)
	if tail := LogTail(logs, logTailLimit); tail != "" {
		slog.ErrorContext(ctx, "sitespeed analysis failed: "+cause, slog.String(podLogAttrKey, tail))
		return
	}
	slog.ErrorContext(ctx, "sitespeed analysis failed: "+cause)
}

// SplitFailure separates a returned analysis error into its cause and any pod
// logs appended after logsMarker.
func SplitFailure(err error) (cause, logs string) {
	if err == nil {
		return "", ""
	}
	text := err.Error()
	cause, logs, ok := strings.Cut(text, LogsMarker)
	if !ok {
		return clip(firstLine(text), statusLimit), ""
	}
	return clip(firstLine(cause), statusLimit), logs
}

// LogTail keeps the end of logs, where a container prints the crash. limit is
// a byte budget. The tail starts on a line boundary when one fits.
func LogTail(logs string, limit int) string {
	logs = strings.TrimSpace(logs)
	if logs == "" || limit <= 0 {
		return ""
	}
	if len(logs) <= limit {
		return logs
	}
	logs = logs[len(logs)-limit:]
	if i := strings.IndexByte(logs, '\n'); i >= 0 && i < len(logs)-1 {
		logs = strings.TrimSpace(logs[i+1:])
	}
	return logs
}

func firstLine(text string) string {
	text = strings.TrimSpace(text)
	if i := strings.IndexByte(text, '\n'); i >= 0 {
		return strings.TrimSpace(text[:i])
	}
	return text
}

func clip(text string, limit int) string {
	if limit <= 0 || len(text) <= limit {
		return text
	}
	return text[:limit]
}
