package kubernetes

import (
	"archive/tar"
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestStreamResultArchive(t *testing.T) {
	var payload bytes.Buffer
	tw := tar.NewWriter(&payload)
	data := "result"
	if err := tw.WriteHeader(&tar.Header{Name: "report/index.html", Mode: 0644, Size: int64(len(data))}); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(tw, data); err != nil {
		t.Fatal(err)
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	size := int64(payload.Len())
	remoteErr := errors.New("remote command failed")

	tests := []struct {
		name      string
		limit     int64
		remoteErr error
		cancel    bool
		wantErr   error
	}{
		{name: "under limit", limit: size + 1},
		{name: "exactly at limit", limit: size},
		{name: "over limit even when executor swallows the write error", limit: size - 1, wantErr: errResultArchiveTooLarge},
		{name: "remote error after receiving a valid tar", limit: size, remoteErr: remoteErr, wantErr: remoteErr},
		{name: "canceled before extraction", limit: size, cancel: true, wantErr: context.Canceled},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			spoolDir, destDir := t.TempDir(), t.TempDir()
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			err := streamResultArchive(ctx, spoolDir, destDir, tc.limit, func(streamCtx context.Context, stdout, stderr io.Writer) error {
				// Split the archive to exercise the cumulative bound.
				b := payload.Bytes()
				if _, err := stdout.Write(b[:512]); err != nil {
					t.Fatal(err)
				}
				_, writeErr := stdout.Write(b[512:])
				if tc.wantErr == errResultArchiveTooLarge {
					if !errors.Is(writeErr, errResultArchiveTooLarge) || streamCtx.Err() != context.Canceled {
						t.Errorf("oversize write: err = %v, context = %v", writeErr, streamCtx.Err())
					}
				} else if writeErr != nil {
					t.Fatal(writeErr)
				}
				if tc.remoteErr != nil {
					// Diagnostic text stays bounded without failing the remote stream.
					msg := strings.Repeat("x", 2*maxExecStderrBytes)
					if n, err := io.WriteString(stderr, msg); n != len(msg) || err != nil {
						t.Errorf("stderr write: n = %d, err = %v", n, err)
					}
				}
				if tc.cancel {
					cancel()
				}
				return tc.remoteErr
			})

			if !errors.Is(err, tc.wantErr) {
				t.Fatalf("streamResultArchive error = %v, want %v", err, tc.wantErr)
			}
			entries, err := os.ReadDir(spoolDir)
			if err != nil || len(entries) != 0 {
				t.Fatalf("spool not cleaned: %v, %v", entries, err)
			}
			result, err := os.ReadFile(filepath.Join(destDir, "report/index.html"))
			if tc.wantErr != nil {
				if !errors.Is(err, os.ErrNotExist) {
					t.Fatalf("failed stream should not extract; got %v", err)
				}
			} else if err != nil || string(result) != data {
				t.Fatalf("extracted result = %q, err = %v", result, err)
			}
		})
	}
}

type shortWriter struct{}

func (shortWriter) Write(p []byte) (int, error) { return len(p) - 1, nil }

func TestArchiveSpoolRetainsShortWrite(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	w := &archiveSpool{dst: shortWriter{}, limit: 10, remaining: 10, cancel: cancel}
	if _, err := io.WriteString(w, "test"); !errors.Is(err, io.ErrShortWrite) {
		t.Fatalf("write error = %v", err)
	}
	if !errors.Is(w.writeError(), io.ErrShortWrite) || ctx.Err() != context.Canceled {
		t.Fatalf("latched error = %v, context error = %v", w.writeError(), ctx.Err())
	}
}
