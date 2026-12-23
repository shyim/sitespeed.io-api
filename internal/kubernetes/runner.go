package kubernetes

import (
	"archive/tar"
	"cmp"
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	"k8s.io/apimachinery/pkg/api/resource"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/watch"
	"k8s.io/client-go/kubernetes"
	"k8s.io/client-go/kubernetes/scheme"
	"k8s.io/client-go/rest"
	"k8s.io/client-go/tools/clientcmd"
	"k8s.io/client-go/tools/remotecommand"

	"github.com/shyim/sitespeed-api/internal/models"
	"github.com/shyim/sitespeed-api/internal/observability"
	"github.com/shyim/sitespeed-api/internal/runner"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
)

const labelApp = "sitespeed-api"
const labelID = "sitespeed-api-id"
const containerOutputDir = "/sitespeed.io"

// Timing for the delete-then-create race: Kubernetes keeps a terminating pod's
// name reserved until deletion finishes, so Create can fail with AlreadyExists
// ("object is being deleted") if we do not wait. Overridable in tests.
var (
	podDeletionTimeout      = 60 * time.Second
	podDeletionPollInterval = 200 * time.Millisecond
	podCreateMaxAttempts    = 5
)

// podAPI is the subset of the Pods client used around create/delete.
type podAPI interface {
	Get(ctx context.Context, name string, opts metav1.GetOptions) (*corev1.Pod, error)
	Create(ctx context.Context, pod *corev1.Pod, opts metav1.CreateOptions) (*corev1.Pod, error)
	Delete(ctx context.Context, name string, opts metav1.DeleteOptions) error
}

type Runner struct {
	clientset             *kubernetes.Clientset
	restConfig            *rest.Config
	image                 string
	namespace             string
	resultBaseDir         string
	maxResultArchiveBytes int64
	timeout               time.Duration
	maxConcurrent         chan struct{}
	nodeSelector          map[string]string
	// inflight is the set of analysis ids whose pod this process is waiting
	// on or copying results from. A second run for one of these ids must not
	// delete that pod, including after sitespeed has exited and the results
	// sidecar is still mounted.
	inflight sync.Map
}

func NewRunner() (*Runner, error) {
	config, err := rest.InClusterConfig()
	if err != nil {
		// Fall back to kubeconfig for local development
		kubeconfig := os.Getenv("KUBECONFIG")
		if kubeconfig == "" {
			kubeconfig = filepath.Join(os.Getenv("HOME"), ".kube", "config")
		}
		config, err = clientcmd.BuildConfigFromFlags("", kubeconfig)
		if err != nil {
			return nil, fmt.Errorf("failed to create kubernetes config: %w", err)
		}
	}

	clientset, err := kubernetes.NewForConfig(config)
	if err != nil {
		return nil, fmt.Errorf("failed to create kubernetes clientset: %w", err)
	}

	img := cmp.Or(os.Getenv("SITESPEED_IMAGE"), "sitespeedio/sitespeed.io:latest")

	namespace := os.Getenv("K8S_NAMESPACE")
	if namespace == "" {
		// Try to read from the in-cluster namespace file
		if data, err := os.ReadFile("/var/run/secrets/kubernetes.io/serviceaccount/namespace"); err == nil {
			namespace = strings.TrimSpace(string(data))
		} else {
			namespace = "default"
		}
	}

	baseDir := cmp.Or(os.Getenv("RESULT_BASE_DIR"), "/tmp/sitespeed-results")
	maxResultArchiveBytes := int64(defaultMaxResultArchiveBytes)
	if v := os.Getenv("K8S_MAX_RESULT_ARCHIVE_BYTES"); v != "" {
		n, err := strconv.ParseInt(v, 10, 64)
		if err != nil || n <= 0 {
			return nil, errors.New("K8S_MAX_RESULT_ARCHIVE_BYTES must be a positive integer")
		}
		maxResultArchiveBytes = n
	}

	timeout := 300 * time.Second
	if v := cmp.Or(os.Getenv("ANALYSIS_TIMEOUT"), os.Getenv("DOCKER_TIMEOUT")); v != "" {
		if d, err := time.ParseDuration(v); err == nil {
			timeout = d
		}
	}

	maxConcurrent := 5
	if v := os.Getenv("MAX_CONCURRENT_ANALYSES"); v != "" {
		if n, err := strconv.Atoi(v); err == nil && n > 0 {
			maxConcurrent = n
		}
	}

	r := &Runner{
		clientset:             clientset,
		restConfig:            config,
		image:                 img,
		namespace:             namespace,
		resultBaseDir:         baseDir,
		maxResultArchiveBytes: maxResultArchiveBytes,
		timeout:               timeout,
		maxConcurrent:         make(chan struct{}, maxConcurrent),
		nodeSelector:          parseNodeSelector(os.Getenv("K8S_NODE_SELECTOR")),
	}

	if err := os.MkdirAll(baseDir, 0755); err != nil {
		return nil, fmt.Errorf("failed to create result base dir: %w", err)
	}

	return r, nil
}

// parseNodeSelector parses a comma-separated list of key=value pairs into a
// node selector map. Returns nil if the input is empty or contains no valid pairs.
func parseNodeSelector(raw string) map[string]string {
	raw = strings.TrimSpace(raw)
	if raw == "" {
		return nil
	}

	selector := make(map[string]string)
	for _, pair := range strings.Split(raw, ",") {
		key, value, ok := strings.Cut(pair, "=")
		key = strings.TrimSpace(key)
		value = strings.TrimSpace(value)
		if !ok || key == "" {
			continue
		}
		selector[key] = value
	}

	if len(selector) == 0 {
		return nil
	}
	return selector
}

func (r *Runner) RunAnalysis(ctx context.Context, id string, req models.ApiAnalyzeRequest) (string, error) {
	ctx, span := observability.Tracer("kubernetes-runner").Start(ctx, "kubernetes.RunAnalysis")
	defer span.End()
	span.SetAttributes(
		attribute.String("analysis.id", id),
		attribute.String("k8s.namespace", r.namespace),
		attribute.String("k8s.image", r.image),
		attribute.Int("analysis.url_count", len(req.URLs)),
	)

	select {
	case r.maxConcurrent <- struct{}{}:
		defer func() { <-r.maxConcurrent }()
	case <-ctx.Done():
		span.SetStatus(codes.Error, "timed out waiting for analysis slot")
		return "", fmt.Errorf("timed out waiting for available analysis slot")
	}

	args := []string{
		"--outputFolder", containerOutputDir,
		"--plugins.add", "analysisstorer",
		"--visualMetrics",
		"--video",
		"--viewPort", "1920x1080",
		"--browsertime.chrome.cleanUserDataDir=true",
		"--browsertime.iterations", "1",
	}
	for key, value := range req.Headers {
		args = append(args, "--browsertime.requestheader", fmt.Sprintf("%s:%s", key, value))
	}
	args = append(args, req.URLs...)

	podName := fmt.Sprintf("sitespeed-%s", id)

	pod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{
			Name:      podName,
			Namespace: r.namespace,
			Labels: map[string]string{
				labelApp: "true",
				labelID:  id,
			},
		},
		Spec: corev1.PodSpec{
			RestartPolicy: corev1.RestartPolicyNever,
			NodeSelector:  r.nodeSelector,
			InitContainers: []corev1.Container{
				{
					Name:  "sitespeed",
					Image: r.image,
					Args:  args,
					Resources: corev1.ResourceRequirements{
						Requests: corev1.ResourceList{
							corev1.ResourceMemory: resource.MustParse("2Gi"),
							corev1.ResourceCPU:    resource.MustParse("1"),
						},
						Limits: corev1.ResourceList{
							corev1.ResourceMemory: resource.MustParse("4Gi"),
							corev1.ResourceCPU:    resource.MustParse("2"),
						},
					},
					VolumeMounts: []corev1.VolumeMount{
						{
							Name:      "dshm",
							MountPath: "/dev/shm",
						},
						{
							Name:      "results",
							MountPath: containerOutputDir,
						},
					},
				},
			},
			Containers: []corev1.Container{
				{
					Name:    "results",
					Image:   "busybox:1.37",
					Command: []string{"sh", "-c", "sleep infinity"},
					Resources: corev1.ResourceRequirements{
						Requests: corev1.ResourceList{
							corev1.ResourceMemory: resource.MustParse("16Mi"),
							corev1.ResourceCPU:    resource.MustParse("10m"),
						},
						Limits: corev1.ResourceList{
							corev1.ResourceMemory: resource.MustParse("64Mi"),
							corev1.ResourceCPU:    resource.MustParse("100m"),
						},
					},
					VolumeMounts: []corev1.VolumeMount{
						{
							Name:      "results",
							MountPath: containerOutputDir,
							ReadOnly:  true,
						},
					},
				},
			},
			Volumes: []corev1.Volume{
				{
					Name: "dshm",
					VolumeSource: corev1.VolumeSource{
						EmptyDir: &corev1.EmptyDirVolumeSource{
							Medium:    corev1.StorageMediumMemory,
							SizeLimit: resource.NewQuantity(2*1024*1024*1024, resource.BinarySI),
						},
					},
				},
				{
					Name: "results",
					VolumeSource: corev1.VolumeSource{
						EmptyDir: &corev1.EmptyDirVolumeSource{},
					},
				},
			},
		},
	}

	podsClient := r.clientset.CoreV1().Pods(r.namespace)

	// Replace a finished or failed pod of the same name, but never a live
	// analysis. A second request for this id used to delete the running pod
	// and surface as HTTP 500 ("pod was deleted unexpectedly").
	createdPod, err := r.createAnalysisPod(ctx, podsClient, pod)
	if err != nil {
		span.RecordError(err)
		if errors.Is(err, runner.ErrAnalysisInProgress) {
			span.SetStatus(codes.Error, "analysis already in progress")
			return "", err
		}
		span.SetStatus(codes.Error, "failed to create pod")
		return "", fmt.Errorf("failed to create pod: %w", err)
	}
	span.SetAttributes(attribute.String("k8s.pod_name", createdPod.Name))
	r.inflight.Store(id, struct{}{})
	defer r.inflight.Delete(id)

	deletePod := func() {
		deleteCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 30*time.Second)
		defer cancel()
		if err := podsClient.Delete(deleteCtx, podName, metav1.DeleteOptions{}); err != nil {
			observability.Errorf(ctx, "Failed to delete pod %s: %v", podName, err)
		}
	}

	// Watch for pod completion
	timeoutCtx, cancel := context.WithTimeout(ctx, r.timeout)
	defer cancel()

	if err := r.waitForInitContainer(timeoutCtx, podName); err != nil {
		if timeoutCtx.Err() != nil {
			if pod, getErr := podsClient.Get(context.WithoutCancel(ctx), podName, metav1.GetOptions{}); getErr == nil {
				if diag := describePodWait(pod); diag != "" {
					err = fmt.Errorf("%w: %s", err, diag)
				}
			}
		}
		logs := r.getPodLogs(ctx, podName)
		observability.FailSpan(span, err, logs)
		deletePod()
		return "", fmt.Errorf("%w%s%s", err, observability.LogsMarker, logs)
	}

	// Copy results from pod
	localResultDir := filepath.Join(r.resultBaseDir, id)
	if err := os.RemoveAll(localResultDir); err != nil {
		observability.Errorf(ctx, "Failed to clean result dir: %v", err)
	}
	if err := os.MkdirAll(localResultDir, 0755); err != nil {
		span.RecordError(err)
		span.SetStatus(codes.Error, "failed to create result dir")
		deletePod()
		return "", fmt.Errorf("failed to create result dir: %w", err)
	}

	if err := r.copyFromPod(ctx, podName, "results", containerOutputDir, localResultDir); err != nil {
		logs := r.getPodLogs(ctx, podName)
		cause := fmt.Errorf("failed to copy results from pod: %w", err)
		observability.FailSpan(span, cause, logs)
		deletePod()
		return "", fmt.Errorf("%w%s%s", cause, observability.LogsMarker, logs)
	}

	deletePod()
	return localResultDir, nil
}

// createAnalysisPod creates pod. A pod for an id in r.inflight is never
// replaced, including while this process copies results after sitespeed has
// exited. A live pod owned by another process is left in place as well.
func (r *Runner) createAnalysisPod(ctx context.Context, pods podAPI, pod *corev1.Pod) (*corev1.Pod, error) {
	id := pod.Labels[labelID]
	return ensurePodRecreated(ctx, pods, pod, func(*corev1.Pod) bool {
		_, ok := r.inflight.Load(id)
		return ok
	})
}

// ensurePodRecreated creates pod. A previous pod of the same name is deleted
// only when it is not a live analysis and keep does not claim it.
//
// The pod name is sitespeed-<id>. Deleting that pod while its sitespeed init
// container is still running cancels the in-flight analysis: the owner then
// fails with "pod was deleted unexpectedly", which the API returns as HTTP 500,
// and the next retry deletes whatever pod replaced it. keep is additionally
// true for a pod this process is still copying results out of, after sitespeed
// itself has exited.
//
// Failed pods, terminating pods, and finished pods with no owner are still
// replaced so a later request can start a new analysis. Create is retried when
// the name is still reserved by a terminating object.
func ensurePodRecreated(ctx context.Context, pods podAPI, pod *corev1.Pod, keep func(*corev1.Pod) bool) (*corev1.Pod, error) {
	existing, err := pods.Get(ctx, pod.Name, metav1.GetOptions{})
	if err != nil && !apierrors.IsNotFound(err) {
		return nil, fmt.Errorf("failed to get pod %s: %w", pod.Name, err)
	}
	if err == nil && keepAnalysisPod(existing, keep) {
		observability.Printf(ctx, "Leaving in-flight analysis pod %s in place", pod.Name)
		return nil, runner.ErrAnalysisInProgress
	}
	if err == nil {
		if delErr := pods.Delete(ctx, pod.Name, metav1.DeleteOptions{}); delErr != nil && !apierrors.IsNotFound(delErr) {
			observability.Errorf(ctx, "Failed to delete existing pod %s: %v", pod.Name, delErr)
		}
		waitCtx, cancel := context.WithTimeout(ctx, podDeletionTimeout)
		waitErr := waitUntilPodDeleted(waitCtx, pods, pod.Name)
		cancel()
		if waitErr != nil {
			return nil, waitErr
		}
	}
	// Get already returned NotFound: do not wait for deletion. A concurrent
	// create can place a live pod on that name while we wait, and the waiter
	// then times out with HTTP 500 even though the analysis is running.

	return createPodWithRetry(ctx, pods, pod, keep)
}

// keepAnalysisPod reports whether pod must not be deleted. Owned pods are kept
// even after sitespeed has exited. Other pods are kept while their sitespeed
// container has not exited.
func keepAnalysisPod(pod *corev1.Pod, keep func(*corev1.Pod) bool) bool {
	if keep != nil && keep(pod) {
		return true
	}
	return liveAnalysisPod(pod)
}

// liveAnalysisPod reports whether pod's sitespeed container is still running
// or has not reported a terminal state yet. A nil pod, a terminating pod, a
// failed pod, and a pod whose sitespeed init container has already exited are
// not live: deleting those does not cancel a browser run that is still going.
func liveAnalysisPod(pod *corev1.Pod) bool {
	if pod == nil || pod.DeletionTimestamp != nil {
		return false
	}
	switch pod.Status.Phase {
	case corev1.PodFailed, corev1.PodSucceeded:
		return false
	}
	for _, cs := range pod.Status.InitContainerStatuses {
		if cs.Name != "sitespeed" {
			continue
		}
		if cs.State.Terminated != nil {
			return false
		}
		return true
	}
	// Just created, or the init container has not reported yet. Treat that as
	// live so a concurrent request cannot delete a pod that has not started.
	return true
}

// waitUntilPodDeleted polls until Get returns NotFound for podName, or ctx ends.
func waitUntilPodDeleted(ctx context.Context, pods podAPI, podName string) error {
	ticker := time.NewTicker(podDeletionPollInterval)
	defer ticker.Stop()

	for {
		_, err := pods.Get(ctx, podName, metav1.GetOptions{})
		if apierrors.IsNotFound(err) {
			return nil
		}
		if err != nil {
			return fmt.Errorf("failed to get pod %s while waiting for deletion: %w", podName, err)
		}

		select {
		case <-ctx.Done():
			return fmt.Errorf("timed out waiting for pod %s to be deleted: %w", podName, ctx.Err())
		case <-ticker.C:
		}
	}
}

// createPodWithRetry creates a pod, retrying when the name is still held by a
// terminating object (AlreadyExists / Conflict). A conflict with a pod that is
// still running an analysis, or that keep claims, returns
// runner.ErrAnalysisInProgress and does not delete that pod.
func createPodWithRetry(ctx context.Context, pods podAPI, pod *corev1.Pod, keep func(*corev1.Pod) bool) (*corev1.Pod, error) {
	var lastErr error
	for attempt := 1; attempt <= podCreateMaxAttempts; attempt++ {
		created, err := pods.Create(ctx, pod, metav1.CreateOptions{})
		if err == nil {
			return created, nil
		}
		if !apierrors.IsAlreadyExists(err) && !apierrors.IsConflict(err) {
			return nil, err
		}
		lastErr = err

		existing, getErr := pods.Get(ctx, pod.Name, metav1.GetOptions{})
		if getErr != nil && !apierrors.IsNotFound(getErr) {
			return nil, fmt.Errorf("failed to get pod %s after create conflict: %w", pod.Name, getErr)
		}
		if getErr == nil && keepAnalysisPod(existing, keep) {
			observability.Printf(ctx, "Leaving in-flight analysis pod %s in place", pod.Name)
			return nil, runner.ErrAnalysisInProgress
		}

		observability.Errorf(ctx, "Create pod %s conflict (attempt %d/%d): %v", pod.Name, attempt, podCreateMaxAttempts, err)

		if delErr := pods.Delete(ctx, pod.Name, metav1.DeleteOptions{}); delErr != nil && !apierrors.IsNotFound(delErr) {
			observability.Errorf(ctx, "Failed to delete conflicting pod %s: %v", pod.Name, delErr)
		}

		waitCtx, cancel := context.WithTimeout(ctx, podDeletionTimeout)
		waitErr := waitUntilPodDeleted(waitCtx, pods, pod.Name)
		cancel()
		if waitErr != nil {
			return nil, fmt.Errorf("%w (after create conflict: %v)", waitErr, lastErr)
		}
	}
	return nil, fmt.Errorf("failed to create pod after %d attempts: %w", podCreateMaxAttempts, lastErr)
}

// podReady reports whether the analysis has reached the point where results can
// be copied: the sitespeed init container has finished successfully and the
// results sidecar is ready. It returns an error for terminal failure states.
func podReady(pod *corev1.Pod) (bool, error) {
	for _, cs := range pod.Status.InitContainerStatuses {
		if cs.Name != "sitespeed" {
			continue
		}
		if err := containerStateFailure("sitespeed init container", cs); err != nil {
			return false, err
		}
	}

	if pod.Status.Phase == corev1.PodFailed {
		return false, podFailedError(pod)
	}

	for _, cs := range pod.Status.ContainerStatuses {
		if cs.Name != "results" {
			continue
		}
		if err := containerStateFailure("results sidecar", cs); err != nil {
			return false, err
		}
		if cs.Ready {
			return true, nil
		}
	}
	return false, nil
}

func containerStateFailure(label string, cs corev1.ContainerStatus) error {
	if term := cs.State.Terminated; term != nil && term.ExitCode != 0 {
		if label == "sitespeed init container" {
			return initContainerFailure(term)
		}
		return terminatedFailure(label, term)
	}
	if wait := cs.State.Waiting; wait != nil && fatalWaitingReason(wait.Reason) {
		msg := fmt.Sprintf("%s waiting: %s", label, wait.Reason)
		if detail := oneLine(wait.Message, 300); detail != "" {
			msg += ": " + detail
		}
		return errors.New(msg)
	}
	return nil
}

func fatalWaitingReason(reason string) bool {
	switch reason {
	case "ImagePullBackOff", "ErrImagePull", "InvalidImageName", "CreateContainerConfigError", "CreateContainerError", "CrashLoopBackOff":
		return true
	default:
		return false
	}
}

func terminatedFailure(label string, term *corev1.ContainerStateTerminated) error {
	msg := fmt.Sprintf("%s failed with exit code %d", label, term.ExitCode)
	if reason := strings.TrimSpace(term.Reason); reason != "" {
		msg += " (" + reason + ")"
	}
	if detail := oneLine(term.Message, 300); detail != "" {
		msg += ": " + detail
	}
	return errors.New(msg)
}

// describePodWait summarises why a pod is not ready yet. Timeout errors use
// this so a Pending pod reports FailedScheduling / Insufficient memory instead
// of a bare deadline.
func describePodWait(pod *corev1.Pod) string {
	if pod == nil {
		return ""
	}
	parts := []string{"phase=" + string(pod.Status.Phase)}
	if pod.Spec.NodeName != "" {
		parts = append(parts, "node="+pod.Spec.NodeName)
	}
	for _, cond := range pod.Status.Conditions {
		if cond.Type == corev1.PodScheduled && cond.Status == corev1.ConditionFalse {
			msg := strings.TrimSpace(cond.Reason)
			if detail := oneLine(cond.Message, 300); detail != "" {
				if msg != "" {
					msg += ": "
				}
				msg += detail
			}
			if msg != "" {
				parts = append(parts, "unschedulable: "+msg)
			}
		}
	}
	for _, cs := range pod.Status.InitContainerStatuses {
		if cs.Name != "sitespeed" {
			continue
		}
		if wait := cs.State.Waiting; wait != nil && wait.Reason != "" {
			parts = append(parts, "sitespeed waiting: "+wait.Reason)
		}
		if term := cs.State.Terminated; term != nil {
			parts = append(parts, fmt.Sprintf("sitespeed exited %d", term.ExitCode))
		}
	}
	for _, cs := range pod.Status.ContainerStatuses {
		if cs.Name != "results" {
			continue
		}
		if wait := cs.State.Waiting; wait != nil && wait.Reason != "" {
			parts = append(parts, "results sidecar waiting: "+wait.Reason)
		}
		if term := cs.State.Terminated; term != nil {
			parts = append(parts, fmt.Sprintf("results sidecar exited %d", term.ExitCode))
		}
	}
	if reason := strings.TrimSpace(pod.Status.Reason); reason != "" {
		parts = append(parts, "reason="+reason)
	}
	return strings.Join(parts, "; ")
}

func initContainerFailure(term *corev1.ContainerStateTerminated) error {
	msg := fmt.Sprintf("sitespeed init container failed with exit code %d", term.ExitCode)
	if reason := strings.TrimSpace(term.Reason); reason != "" {
		msg += " (" + reason + ")"
	}
	if detail := oneLine(term.Message, 300); detail != "" {
		msg += ": " + detail
	}
	return errors.New(msg)
}

func podFailedError(pod *corev1.Pod) error {
	msg := "sitespeed pod failed"
	if reason := strings.TrimSpace(pod.Status.Reason); reason != "" {
		msg += " (" + reason + ")"
	}
	if detail := oneLine(pod.Status.Message, 300); detail != "" {
		msg += ": " + detail
	}
	return errors.New(msg)
}

func oneLine(text string, limit int) string {
	text = strings.TrimSpace(text)
	if text == "" {
		return ""
	}
	if i := strings.IndexAny(text, "\r\n"); i >= 0 {
		text = strings.TrimSpace(text[:i])
	}
	if limit > 0 && len(text) > limit {
		text = text[:limit]
	}
	return text
}

// waitForInitContainer blocks until the analysis pod is ready to copy results
// from, or the context expires. It re-establishes the watch on transient
// errors (e.g. the apiserver expiring the resource version) instead of failing
// the analysis, and primes itself with an initial Get so an already-ready pod
// is never missed.
func (r *Runner) waitForInitContainer(ctx context.Context, podName string) error {
	pods := r.clientset.CoreV1().Pods(r.namespace)

	for {
		// Snapshot current state. This both catches a pod that became ready
		// before the watch is established and gives us a fresh resource
		// version to watch from, avoiding "too old resource version" errors.
		pod, err := pods.Get(ctx, podName, metav1.GetOptions{})
		if err != nil {
			if apierrors.IsNotFound(err) {
				return fmt.Errorf("pod was deleted unexpectedly")
			}
			return fmt.Errorf("failed to get pod: %w", err)
		}
		if ready, err := podReady(pod); err != nil || ready {
			return err
		}

		watcher, err := pods.Watch(ctx, metav1.ListOptions{
			FieldSelector:   fmt.Sprintf("metadata.name=%s", podName),
			ResourceVersion: pod.ResourceVersion,
		})
		if err != nil {
			return fmt.Errorf("failed to watch pod: %w", err)
		}

		restart, err := r.watchUntilReady(ctx, watcher)
		watcher.Stop()
		if err != nil {
			return err
		}
		if !restart {
			return nil
		}
		// Transient watch error or closed channel: loop to re-Get and re-watch.
	}
}

// watchUntilReady consumes a single watch until the pod is ready (restart=false,
// err=nil), hits a terminal failure (err set), or the watch should be
// re-established (restart=true). The caller is responsible for stopping the
// watcher.
func (r *Runner) watchUntilReady(ctx context.Context, watcher watch.Interface) (restart bool, err error) {
	for {
		select {
		case <-ctx.Done():
			return false, fmt.Errorf("timed out waiting for pod: %w", ctx.Err())
		case event, ok := <-watcher.ResultChan():
			if !ok {
				// Channel closed (server-side timeout or dropped connection):
				// re-establish rather than treating it as a failure.
				return true, nil
			}

			switch event.Type {
			case watch.Modified, watch.Added:
				pod, ok := event.Object.(*corev1.Pod)
				if !ok {
					continue
				}
				if ready, err := podReady(pod); err != nil || ready {
					return false, err
				}
			case watch.Deleted:
				return false, fmt.Errorf("pod was deleted unexpectedly")
			case watch.Error:
				// The apiserver sent an error (commonly "too old resource
				// version", code 410). This is recoverable: re-list and re-watch.
				observability.Errorf(ctx, "watch error, re-establishing watch: %v", event.Object)
				return true, nil
			}
		}
	}
}

func (r *Runner) copyFromPod(ctx context.Context, podName, containerName, srcPath, destDir string) error {
	req := r.clientset.CoreV1().RESTClient().Post().
		Resource("pods").
		Name(podName).
		Namespace(r.namespace).
		SubResource("exec").
		VersionedParams(&corev1.PodExecOptions{
			Container: containerName,
			Command:   []string{"tar", "cf", "-", "-C", srcPath, "."},
			Stdout:    true,
			Stderr:    true,
		}, scheme.ParameterCodec)

	exec, err := remotecommand.NewSPDYExecutor(r.restConfig, "POST", req.URL())
	if err != nil {
		return fmt.Errorf("failed to create executor: %w", err)
	}

	return streamResultArchive(ctx, r.resultBaseDir, destDir, r.maxResultArchiveBytes,
		func(ctx context.Context, stdout, stderr io.Writer) error {
			return exec.StreamWithContext(ctx, remotecommand.StreamOptions{Stdout: stdout, Stderr: stderr})
		})
}

func extractTar(reader io.Reader, destDir string) error {
	tr := tar.NewReader(reader)
	for {
		header, err := tr.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		if err != nil {
			return fmt.Errorf("tar read error: %w", err)
		}

		name := header.Name
		if name == "" || name == "." {
			continue
		}

		target := filepath.Join(destDir, filepath.FromSlash(name))

		// Prevent path traversal
		if !strings.HasPrefix(filepath.Clean(target), filepath.Clean(destDir)+string(os.PathSeparator)) {
			continue
		}

		switch header.Typeflag {
		case tar.TypeDir:
			if err := os.MkdirAll(target, 0755); err != nil {
				return fmt.Errorf("mkdir failed: %w", err)
			}
		case tar.TypeReg:
			if err := os.MkdirAll(filepath.Dir(target), 0755); err != nil {
				return fmt.Errorf("mkdir failed: %w", err)
			}
			if err := extractFile(target, tr); err != nil {
				return err
			}
		}
	}

	return nil
}

func extractFile(target string, r io.Reader) error {
	f, err := os.Create(target)
	if err != nil {
		return fmt.Errorf("create file failed: %w", err)
	}
	defer func() { _ = f.Close() }()
	if _, err := io.Copy(f, r); err != nil {
		return fmt.Errorf("write file failed: %w", err)
	}
	return nil
}

func (r *Runner) getPodLogs(ctx context.Context, podName string) string {
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 10*time.Second)
	defer cancel()

	// Multi-URL runs emit dozens of lines per page. A 50-line tail keeps the
	// last successful URL and drops an earlier UrlLoadError, which is what
	// production 4- and 5-URL failures looked like in APM.
	tailLines := int64(400)
	req := r.clientset.CoreV1().Pods(r.namespace).GetLogs(podName, &corev1.PodLogOptions{
		Container: "sitespeed",
		TailLines: &tailLines,
	})

	stream, err := req.Stream(ctx)
	if err != nil {
		return fmt.Sprintf("(failed to get logs: %v)", err)
	}
	defer func() { _ = stream.Close() }()

	out, err := io.ReadAll(stream)
	if err != nil {
		return fmt.Sprintf("(failed to read logs: %v)", err)
	}
	return string(out)
}

func (r *Runner) CleanupOrphaned(ctx context.Context) error {
	pods, err := r.clientset.CoreV1().Pods(r.namespace).List(ctx, metav1.ListOptions{
		LabelSelector: labelApp + "=true",
	})
	if err != nil {
		return fmt.Errorf("failed to list pods: %w", err)
	}

	threshold := time.Now().Add(-2 * r.timeout)
	for _, pod := range pods.Items {
		if pod.CreationTimestamp.Time.Before(threshold) {
			observability.Printf(ctx, "Cleaning up orphaned pod %s (created %s)", pod.Name, pod.CreationTimestamp.Format(time.RFC3339))
			if err := r.clientset.CoreV1().Pods(r.namespace).Delete(ctx, pod.Name, metav1.DeleteOptions{}); err != nil {
				observability.Errorf(ctx, "Failed to delete orphaned pod %s: %v", pod.Name, err)
			}
		}
	}

	return nil
}

func (r *Runner) CleanupStaleResultDirs(maxAgeMinutes int) {
	entries, err := os.ReadDir(r.resultBaseDir)
	if err != nil {
		observability.Errorf(context.Background(), "Failed to read result base dir: %v", err)
		return
	}

	maxAge := time.Duration(maxAgeMinutes) * time.Minute
	now := time.Now()

	for _, entry := range entries {
		if !entry.IsDir() {
			continue
		}
		info, err := entry.Info()
		if err != nil {
			continue
		}
		if now.Sub(info.ModTime()) > maxAge {
			fullPath := filepath.Join(r.resultBaseDir, entry.Name())
			if err := os.RemoveAll(fullPath); err != nil {
				observability.Errorf(context.Background(), "Failed to clean up stale result dir %s: %v", fullPath, err)
			} else {
				observability.Printf(context.Background(), "Cleaned up stale result dir (%dmin old): %s", int(now.Sub(info.ModTime()).Minutes()), fullPath)
			}
		}
	}
}

func (r *Runner) Close() error {
	return nil
}
