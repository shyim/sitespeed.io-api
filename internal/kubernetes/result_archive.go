package kubernetes

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"sync"
)

const (
	defaultMaxResultArchiveBytes = 256 << 20
	maxExecStderrBytes           = 8 << 10
)

var errResultArchiveTooLarge = errors.New("Sitespeed result tar exceeds the archive size limit")

type resultStream func(context.Context, io.Writer, io.Writer) error

func streamResultArchive(ctx context.Context, spoolDir, destDir string, limit int64, stream resultStream) error {
	// Keep the spool in a private directory so stale-result cleanup can
	// reclaim it after an abrupt process exit, even on persistent storage.
	tmpDir, err := os.MkdirTemp(spoolDir, ".sitespeed-result-")
	if err != nil {
		return fmt.Errorf("create result archive spool directory: %w", err)
	}
	defer func() { _ = os.RemoveAll(tmpDir) }()
	archive, err := os.CreateTemp(tmpDir, "*.tar")
	if err != nil {
		return fmt.Errorf("create result archive spool: %w", err)
	}
	defer func() { _ = archive.Close() }()

	streamCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	stdout := &archiveSpool{dst: archive, remaining: limit, limit: limit, cancel: cancel}
	var stderr execStderr
	streamErr := stream(streamCtx, stdout, &stderr)

	// The Kubernetes exec transport can log writer errors without returning
	// them, or return context.Canceled after the writer cancels the stream.
	if err := stdout.writeError(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if streamErr != nil {
		return fmt.Errorf("exec failed: %w (stderr: %s)", streamErr, stderr.String())
	}
	if _, err := archive.Seek(0, io.SeekStart); err != nil {
		return fmt.Errorf("rewind result archive: %w", err)
	}

	return extractTar(contextReader{ctx: ctx, r: archive}, destDir)
}

type archiveSpool struct {
	mu        sync.Mutex
	dst       io.Writer
	remaining int64
	limit     int64
	err       error
	cancel    context.CancelFunc
}

func (w *archiveSpool) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.err != nil {
		return 0, w.err
	}
	if int64(len(p)) > w.remaining {
		w.err = fmt.Errorf("%w (%d bytes)", errResultArchiveTooLarge, w.limit)
		w.cancel()
		return 0, w.err
	}
	n, err := w.dst.Write(p)
	w.remaining -= int64(n)
	if err == nil && n != len(p) {
		err = io.ErrShortWrite
	}
	if err != nil {
		w.err = fmt.Errorf("write result archive spool: %w", err)
		w.cancel()
	}
	return n, w.err
}

func (w *archiveSpool) writeError() error {
	w.mu.Lock()
	defer w.mu.Unlock()
	return w.err
}

type execStderr struct {
	mu        sync.Mutex
	buf       bytes.Buffer
	truncated bool
}

func (w *execStderr) Write(p []byte) (int, error) {
	w.mu.Lock()
	defer w.mu.Unlock()
	n := min(len(p), maxExecStderrBytes-w.buf.Len())
	_, _ = w.buf.Write(p[:n])
	w.truncated = w.truncated || n < len(p)
	return len(p), nil
}

func (w *execStderr) String() string {
	w.mu.Lock()
	defer w.mu.Unlock()
	if w.truncated {
		return w.buf.String() + " [truncated]"
	}
	return w.buf.String()
}

type contextReader struct {
	ctx context.Context
	r   io.Reader
}

func (r contextReader) Read(p []byte) (int, error) {
	if err := r.ctx.Err(); err != nil {
		return 0, err
	}
	return r.r.Read(p)
}
