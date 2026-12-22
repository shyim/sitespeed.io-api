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
	cause = EnrichCause(cause, logs)
	span.RecordError(errors.New(cause))
	if excerpt := RelevantLogExcerpt(logs, logTailLimit); excerpt != "" {
		span.SetAttributes(attribute.String(podLogAttrKey, excerpt))
	}
	span.SetStatus(codes.Error, cause)
}

// LogFailure writes one error log whose message is the cause. The log excerpt
// is a structured attribute so pattern grouping stays on the exit code or reason.
func LogFailure(ctx context.Context, err error) {
	if err == nil {
		return
	}
	cause, logs := SplitFailure(err)
	cause = EnrichCause(cause, logs)
	if excerpt := RelevantLogExcerpt(logs, logTailLimit); excerpt != "" {
		slog.ErrorContext(ctx, "sitespeed analysis failed: "+cause, slog.String(podLogAttrKey, excerpt))
		return
	}
	slog.ErrorContext(ctx, "sitespeed analysis failed: "+cause)
}

// EnrichCause appends a sitespeed log hint to cause when the logs explain the
// failure better than an exit code alone. Multi-URL runs often finish with a
// successful last page, so the hint is taken from the first load error rather
// than the last log line.
func EnrichCause(cause, logs string) string {
	hint := ExtractLogCause(logs)
	if hint == "" {
		return cause
	}
	if cause == "" {
		return hint
	}
	if strings.Contains(cause, hint) {
		return cause
	}
	return cause + ": " + hint
}

// ExtractLogCause returns the sitespeed line that best explains why a run
// failed. Empty when the logs contain no known failure marker.
func ExtractLogCause(logs string) string {
	var marked, loadErr, couldNot, oom, fallback string
	for _, line := range strings.Split(logs, "\n") {
		text := stripLogPrefix(line)
		if text == "" {
			continue
		}
		switch {
		case marked == "" && strings.Contains(text, "Mark run as failure with message:"):
			marked = clip(text, statusLimit)
		case loadErr == "" && strings.Contains(text, "UrlLoadError:"):
			loadErr = clip(text, statusLimit)
		case couldNot == "" && strings.Contains(text, "Could not load URL"):
			couldNot = clip(text, statusLimit)
		case oom == "" && (strings.Contains(strings.ToLower(text), "oomkilled") || strings.Contains(strings.ToLower(text), "out of memory")):
			oom = clip(text, statusLimit)
		case fallback == "" && (strings.Contains(line, "ERROR:") || strings.HasPrefix(text, "ERROR ")):
			fallback = clip(text, statusLimit)
		}
	}
	switch {
	case marked != "":
		return marked
	case loadErr != "":
		return loadErr
	case couldNot != "":
		return couldNot
	case oom != "":
		return oom
	default:
		return fallback
	}
}

// RelevantLogExcerpt keeps the part of logs that explains the failure. A
// trailing success line from a later URL must not hide an earlier UrlLoadError.
func RelevantLogExcerpt(logs string, limit int) string {
	logs = strings.TrimSpace(logs)
	if logs == "" || limit <= 0 {
		return ""
	}
	hint := ExtractLogCause(logs)
	if hint == "" {
		return LogTail(logs, limit)
	}
	idx := -1
	for _, marker := range []string{"Could not load URL", "UrlLoadError", "Mark run as failure", hint} {
		if i := strings.Index(logs, marker); i >= 0 && (idx < 0 || i < idx) {
			idx = i
		}
	}
	if idx < 0 {
		return LogTail(logs, limit)
	}
	start := strings.LastIndex(logs[:idx], "\n")
	if start < 0 {
		start = 0
	} else {
		start++
	}
	excerpt := strings.TrimSpace(logs[start:])
	if len(excerpt) <= limit {
		return excerpt
	}
	return strings.TrimSpace(excerpt[:limit])
}

func stripLogPrefix(line string) string {
	text := strings.TrimSpace(line)
	if text == "" {
		return ""
	}
	if strings.HasPrefix(text, "[") {
		if i := strings.Index(text, "] "); i >= 0 && i+2 < len(text) {
			text = strings.TrimSpace(text[i+2:])
		}
	}
	for _, level := range []string{"INFO: ", "ERROR: ", "WARNING: ", "WARN: ", "DEBUG: "} {
		if strings.HasPrefix(text, level) {
			return strings.TrimSpace(strings.TrimPrefix(text, level))
		}
	}
	return text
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
