package kubernetes

import (
	"context"
	"errors"
	"maps"
	"strings"
	"sync"
	"testing"
	"time"

	corev1 "k8s.io/api/core/v1"
	apierrors "k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime/schema"

	"github.com/shyim/sitespeed-api/internal/runner"
)

// stubPods is a minimal podAPI for delete/create race tests.
type stubPods struct {
	mu sync.Mutex

	// exists reports whether Get should see the pod. When terminating is true,
	// Create fails with AlreadyExists ("object is being deleted").
	exists      bool
	terminating bool

	getCalls    int
	createCalls int
	deleteCalls int

	// afterGetsGone makes the pod disappear after this many Get calls (0 = never
	// auto-clear). Used to simulate asynchronous termination.
	afterGetsGone int

	// createFailTimes makes the first N Create calls return AlreadyExists even
	// when the pod is gone, then succeed (extra race window).
	createFailTimes int

	createErr error // non-conflict create error, if set

	// phase and initStatuses are copied onto pods returned by Get.
	phase        corev1.PodPhase
	initStatuses []corev1.ContainerStatus
}

func (s *stubPods) Get(_ context.Context, name string, _ metav1.GetOptions) (*corev1.Pod, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.getCalls++
	if s.afterGetsGone > 0 && s.getCalls >= s.afterGetsGone {
		s.exists = false
		s.terminating = false
	}
	if !s.exists {
		return nil, apierrors.NewNotFound(schema.GroupResource{Resource: "pods"}, name)
	}
	pod := &corev1.Pod{
		ObjectMeta: metav1.ObjectMeta{Name: name},
		Status: corev1.PodStatus{
			Phase:                 s.phase,
			InitContainerStatuses: s.initStatuses,
		},
	}
	if s.terminating {
		ts := metav1.Now()
		pod.DeletionTimestamp = &ts
	}
	return pod, nil
}

func (s *stubPods) Delete(_ context.Context, _ string, _ metav1.DeleteOptions) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.deleteCalls++
	if !s.exists {
		return apierrors.NewNotFound(schema.GroupResource{Resource: "pods"}, "pod")
	}
	// Mark terminating; stay visible until afterGetsGone / test clears it.
	s.terminating = true
	if s.afterGetsGone == 0 {
		// Immediate deletion when no delayed termination is configured.
		s.exists = false
		s.terminating = false
	}
	return nil
}

func (s *stubPods) Create(_ context.Context, pod *corev1.Pod, _ metav1.CreateOptions) (*corev1.Pod, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.createCalls++
	if s.createErr != nil {
		return nil, s.createErr
	}
	if s.exists || s.terminating {
		return nil, apierrors.NewAlreadyExists(schema.GroupResource{Resource: "pods"}, pod.Name)
	}
	if s.createFailTimes > 0 {
		s.createFailTimes--
		// Mimic apiserver: name still reserved briefly after NotFound from Get.
		return nil, apierrors.NewAlreadyExists(schema.GroupResource{Resource: "pods"}, pod.Name)
	}
	s.exists = true
	return pod.DeepCopy(), nil
}

func TestParseNodeSelector(t *testing.T) {
	tests := []struct {
		name string
		raw  string
		want map[string]string
	}{
		{name: "empty", raw: "", want: nil},
		{name: "whitespace only", raw: "   ", want: nil},
		{name: "single pair", raw: "disktype=ssd", want: map[string]string{"disktype": "ssd"}},
		{
			name: "multiple pairs",
			raw:  "disktype=ssd,pool=ci",
			want: map[string]string{"disktype": "ssd", "pool": "ci"},
		},
		{
			name: "trims whitespace around pairs",
			raw:  " disktype = ssd , pool = ci ",
			want: map[string]string{"disktype": "ssd", "pool": "ci"},
		},
		{
			name: "skips entries without a key",
			raw:  "=ssd,pool=ci",
			want: map[string]string{"pool": "ci"},
		},
		{
			name: "skips entries without an equals sign",
			raw:  "broken,pool=ci",
			want: map[string]string{"pool": "ci"},
		},
		{name: "empty value is allowed", raw: "drain=", want: map[string]string{"drain": ""}},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			got := parseNodeSelector(tt.raw)
			if !maps.Equal(got, tt.want) {
				t.Errorf("parseNodeSelector(%q) = %v, want %v", tt.raw, got, tt.want)
			}
		})
	}
}

func TestPodReady(t *testing.T) {
	initOK := corev1.ContainerStatus{
		Name:  "sitespeed",
		State: corev1.ContainerState{Terminated: &corev1.ContainerStateTerminated{ExitCode: 0}},
	}
	resultsReady := corev1.ContainerStatus{Name: "results", Ready: true}

	tests := []struct {
		name      string
		pod       *corev1.Pod
		wantReady bool
		wantErr   bool
		wantText  string
	}{
		{
			name: "init running, not ready yet",
			pod:  &corev1.Pod{Status: corev1.PodStatus{Phase: corev1.PodPending}},
		},
		{
			name: "init done, sidecar not ready yet",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{initOK},
				ContainerStatuses:     []corev1.ContainerStatus{{Name: "results", Ready: false}},
			}},
		},
		{
			name: "ready",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{initOK},
				ContainerStatuses:     []corev1.ContainerStatus{resultsReady},
			}},
			wantReady: true,
		},
		{
			name: "init container failed",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{{
					Name:  "sitespeed",
					State: corev1.ContainerState{Terminated: &corev1.ContainerStateTerminated{ExitCode: 1}},
				}},
			}},
			wantErr: true,
		},
		{
			name: "init container oom",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{{
					Name: "sitespeed",
					State: corev1.ContainerState{Terminated: &corev1.ContainerStateTerminated{
						ExitCode: 137,
						Reason:   "OOMKilled",
						Message:  "Container exceeded memory limit",
					}},
				}},
			}},
			wantErr:  true,
			wantText: "sitespeed init container failed with exit code 137 (OOMKilled): Container exceeded memory limit",
		},
		{
			name:    "pod failed phase",
			pod:     &corev1.Pod{Status: corev1.PodStatus{Phase: corev1.PodFailed}},
			wantErr: true,
		},
		{
			name: "results sidecar oom",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{initOK},
				ContainerStatuses: []corev1.ContainerStatus{{
					Name: "results",
					State: corev1.ContainerState{Terminated: &corev1.ContainerStateTerminated{
						ExitCode: 137,
						Reason:   "OOMKilled",
					}},
				}},
			}},
			wantErr:  true,
			wantText: "results sidecar failed with exit code 137 (OOMKilled)",
		},
		{
			name: "sitespeed image pull backoff",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				InitContainerStatuses: []corev1.ContainerStatus{{
					Name: "sitespeed",
					State: corev1.ContainerState{Waiting: &corev1.ContainerStateWaiting{
						Reason:  "ImagePullBackOff",
						Message: "Back-off pulling image",
					}},
				}},
			}},
			wantErr:  true,
			wantText: "sitespeed init container waiting: ImagePullBackOff: Back-off pulling image",
		},
		{
			name: "pod evicted for memory",
			pod: &corev1.Pod{Status: corev1.PodStatus{
				Phase:   corev1.PodFailed,
				Reason:  "Evicted",
				Message: "The node was low on resource: memory.",
			}},
			wantErr:  true,
			wantText: "sitespeed pod failed (Evicted): The node was low on resource: memory.",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			ready, err := podReady(tt.pod)
			if (err != nil) != tt.wantErr {
				t.Fatalf("podReady() err = %v, wantErr %v", err, tt.wantErr)
			}
			if ready != tt.wantReady {
				t.Errorf("podReady() ready = %v, want %v", ready, tt.wantReady)
			}
			if tt.wantText != "" && (err == nil || err.Error() != tt.wantText) {
				t.Errorf("podReady() err = %v, want %q", err, tt.wantText)
			}
		})
	}
}

func TestWaitUntilPodDeleted(t *testing.T) {
	prevInterval := podDeletionPollInterval
	podDeletionPollInterval = time.Millisecond
	t.Cleanup(func() { podDeletionPollInterval = prevInterval })

	t.Run("already gone", func(t *testing.T) {
		pods := &stubPods{exists: false}
		if err := waitUntilPodDeleted(context.Background(), pods, "sitespeed-abc"); err != nil {
			t.Fatalf("waitUntilPodDeleted() = %v", err)
		}
		if pods.getCalls < 1 {
			t.Fatalf("expected at least one Get, got %d", pods.getCalls)
		}
	})

	t.Run("waits until terminating pod is gone", func(t *testing.T) {
		pods := &stubPods{exists: true, terminating: true, afterGetsGone: 3}
		if err := waitUntilPodDeleted(context.Background(), pods, "sitespeed-abc"); err != nil {
			t.Fatalf("waitUntilPodDeleted() = %v", err)
		}
		if pods.getCalls < 3 {
			t.Fatalf("expected Get to poll until gone, got %d calls", pods.getCalls)
		}
		if pods.exists {
			t.Fatal("expected pod to be gone")
		}
	})

	t.Run("times out while still present", func(t *testing.T) {
		pods := &stubPods{exists: true, terminating: true}
		ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
		defer cancel()
		err := waitUntilPodDeleted(ctx, pods, "sitespeed-abc")
		if err == nil {
			t.Fatal("expected timeout error")
		}
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected DeadlineExceeded, got %v", err)
		}
	})
}

func TestCreatePodWithRetry(t *testing.T) {
	prevInterval := podDeletionPollInterval
	prevAttempts := podCreateMaxAttempts
	podDeletionPollInterval = time.Millisecond
	podCreateMaxAttempts = 5
	t.Cleanup(func() {
		podDeletionPollInterval = prevInterval
		podCreateMaxAttempts = prevAttempts
	})

	newPod := func() *corev1.Pod {
		return &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-abc", Namespace: "default"}}
	}

	t.Run("succeeds immediately when name is free", func(t *testing.T) {
		pods := &stubPods{}
		got, err := createPodWithRetry(context.Background(), pods, newPod(), nil)
		if err != nil {
			t.Fatalf("createPodWithRetry() = %v", err)
		}
		if got.Name != "sitespeed-abc" {
			t.Fatalf("got name %q", got.Name)
		}
		if pods.createCalls != 1 {
			t.Fatalf("createCalls = %d, want 1", pods.createCalls)
		}
	})

	t.Run("retries while object is being deleted", func(t *testing.T) {
		pods := &stubPods{
			exists:          true,
			terminating:     true,
			afterGetsGone:   2,
			createFailTimes: 1, // one AlreadyExists after Get reports NotFound
		}
		got, err := createPodWithRetry(context.Background(), pods, newPod(), nil)
		if err != nil {
			t.Fatalf("createPodWithRetry() = %v", err)
		}
		if got.Name != "sitespeed-abc" {
			t.Fatalf("got name %q", got.Name)
		}
		if pods.createCalls < 2 {
			t.Fatalf("expected retries, createCalls = %d", pods.createCalls)
		}
		if pods.deleteCalls < 1 {
			t.Fatalf("expected Delete on conflict, deleteCalls = %d", pods.deleteCalls)
		}
	})

	t.Run("non-conflict errors are not retried", func(t *testing.T) {
		pods := &stubPods{
			createErr: apierrors.NewForbidden(schema.GroupResource{Resource: "pods"}, "sitespeed-abc", errors.New("denied")),
		}
		_, err := createPodWithRetry(context.Background(), pods, newPod(), nil)
		if err == nil {
			t.Fatal("expected error")
		}
		if !apierrors.IsForbidden(err) {
			t.Fatalf("expected forbidden, got %v", err)
		}
		if pods.createCalls != 1 {
			t.Fatalf("createCalls = %d, want 1", pods.createCalls)
		}
	})
}

func TestEnsurePodRecreated(t *testing.T) {
	prevInterval := podDeletionPollInterval
	podDeletionPollInterval = time.Millisecond
	t.Cleanup(func() { podDeletionPollInterval = prevInterval })

	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-shopmon-prod-environment-1", Namespace: "default"}}

	t.Run("deletes terminating pod then creates", func(t *testing.T) {
		pods := &stubPods{
			exists:        true,
			terminating:   true,
			afterGetsGone: 3,
		}
		got, err := ensurePodRecreated(context.Background(), pods, pod, nil)
		if err != nil {
			t.Fatalf("ensurePodRecreated() = %v", err)
		}
		if got.Name != pod.Name {
			t.Fatalf("got name %q", got.Name)
		}
		if pods.deleteCalls < 1 {
			t.Fatalf("expected initial Delete, deleteCalls = %d", pods.deleteCalls)
		}
		if pods.createCalls < 1 {
			t.Fatalf("expected Create, createCalls = %d", pods.createCalls)
		}
		if !pods.exists {
			t.Fatal("expected created pod to exist")
		}
	})

	t.Run("creates when no prior pod", func(t *testing.T) {
		pods := &stubPods{}
		got, err := ensurePodRecreated(context.Background(), pods, pod, nil)
		if err != nil {
			t.Fatalf("ensurePodRecreated() = %v", err)
		}
		if got.Name != pod.Name {
			t.Fatalf("got name %q", got.Name)
		}
		if pods.createCalls != 1 {
			t.Fatalf("createCalls = %d, want 1", pods.createCalls)
		}
		if pods.deleteCalls != 0 {
			t.Fatalf("deleteCalls = %d, want 0", pods.deleteCalls)
		}
	})
}

func runningSitespeedPod() *stubPods {
	return &stubPods{
		exists: true,
		phase:  corev1.PodRunning,
		initStatuses: []corev1.ContainerStatus{{
			Name:  "sitespeed",
			State: corev1.ContainerState{Running: &corev1.ContainerStateRunning{}},
		}},
	}
}

func finishedSitespeedPod() *stubPods {
	return &stubPods{
		exists: true,
		phase:  corev1.PodRunning,
		initStatuses: []corev1.ContainerStatus{{
			Name:  "sitespeed",
			State: corev1.ContainerState{Terminated: &corev1.ContainerStateTerminated{ExitCode: 0}},
		}},
	}
}

func TestEnsurePodRecreatedLeavesRunningAnalysis(t *testing.T) {
	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-shopmon-prod-environment-1704", Namespace: "default"}}

	t.Run("init container still running", func(t *testing.T) {
		pods := runningSitespeedPod()
		_, err := ensurePodRecreated(context.Background(), pods, pod, nil)
		if !errors.Is(err, runner.ErrAnalysisInProgress) {
			t.Fatalf("ensurePodRecreated() = %v, want ErrAnalysisInProgress", err)
		}
		if pods.deleteCalls != 0 {
			t.Fatalf("deleted running pod %d times", pods.deleteCalls)
		}
		if pods.createCalls != 0 {
			t.Fatalf("createCalls = %d, want 0", pods.createCalls)
		}
		if !pods.exists {
			t.Fatal("running pod was removed")
		}
	})

	t.Run("pod just created, status not populated yet", func(t *testing.T) {
		pods := &stubPods{exists: true}
		_, err := ensurePodRecreated(context.Background(), pods, pod, nil)
		if !errors.Is(err, runner.ErrAnalysisInProgress) {
			t.Fatalf("ensurePodRecreated() = %v, want ErrAnalysisInProgress", err)
		}
		if pods.deleteCalls != 0 {
			t.Fatalf("deleted just-created pod %d times", pods.deleteCalls)
		}
	})

	t.Run("owned pod is kept after sitespeed exits", func(t *testing.T) {
		pods := finishedSitespeedPod()
		keep := func(*corev1.Pod) bool { return true }
		_, err := ensurePodRecreated(context.Background(), pods, pod, keep)
		if !errors.Is(err, runner.ErrAnalysisInProgress) {
			t.Fatalf("ensurePodRecreated() = %v, want ErrAnalysisInProgress", err)
		}
		if pods.deleteCalls != 0 {
			t.Fatalf("deleted owned pod while results were still held, deleteCalls = %d", pods.deleteCalls)
		}
	})

	t.Run("failed pod is still replaced", func(t *testing.T) {
		prevInterval := podDeletionPollInterval
		podDeletionPollInterval = time.Millisecond
		t.Cleanup(func() { podDeletionPollInterval = prevInterval })

		pods := &stubPods{exists: true, phase: corev1.PodFailed}
		got, err := ensurePodRecreated(context.Background(), pods, pod, nil)
		if err != nil {
			t.Fatalf("ensurePodRecreated() = %v", err)
		}
		if got.Name != pod.Name {
			t.Fatalf("got name %q", got.Name)
		}
		if pods.deleteCalls < 1 {
			t.Fatalf("expected failed pod to be deleted, deleteCalls = %d", pods.deleteCalls)
		}
	})

	t.Run("finished unowned pod is replaced", func(t *testing.T) {
		prevInterval := podDeletionPollInterval
		podDeletionPollInterval = time.Millisecond
		t.Cleanup(func() { podDeletionPollInterval = prevInterval })

		pods := finishedSitespeedPod()
		if _, err := ensurePodRecreated(context.Background(), pods, pod, nil); err != nil {
			t.Fatalf("ensurePodRecreated() = %v", err)
		}
		if pods.deleteCalls < 1 {
			t.Fatalf("expected finished pod to be deleted, deleteCalls = %d", pods.deleteCalls)
		}
	})
}

func TestCreatePodWithRetryDoesNotDeleteLivePod(t *testing.T) {
	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-shopmon-prod-environment-286"}}
	pods := runningSitespeedPod()
	_, err := createPodWithRetry(context.Background(), pods, pod, nil)
	if !errors.Is(err, runner.ErrAnalysisInProgress) {
		t.Fatalf("createPodWithRetry() = %v, want ErrAnalysisInProgress", err)
	}
	if pods.deleteCalls != 0 {
		t.Fatalf("conflict with a running pod deleted it %d times", pods.deleteCalls)
	}
	if pods.createCalls != 1 {
		t.Fatalf("createCalls = %d, want 1", pods.createCalls)
	}
}

func TestCreateAnalysisPodKeepsInFlightCopy(t *testing.T) {
	const id = "shopmon-prod-environment-164"
	r := &Runner{}
	r.inflight.Store(id, struct{}{})

	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{
		Name:      "sitespeed-" + id,
		Namespace: "default",
		Labels:    map[string]string{labelID: id},
	}}
	pods := finishedSitespeedPod()
	_, err := r.createAnalysisPod(context.Background(), pods, pod)
	if !errors.Is(err, runner.ErrAnalysisInProgress) {
		t.Fatalf("createAnalysisPod() = %v, want ErrAnalysisInProgress", err)
	}
	if pods.deleteCalls != 0 {
		t.Fatalf("in-flight result copy deleted the pod %d times", pods.deleteCalls)
	}
}

func TestConcurrentEnsurePodRecreatedDoesNotDeleteLivePod(t *testing.T) {
	prevInterval := podDeletionPollInterval
	prevTimeout := podDeletionTimeout
	podDeletionPollInterval = time.Millisecond
	podDeletionTimeout = 200 * time.Millisecond
	t.Cleanup(func() {
		podDeletionPollInterval = prevInterval
		podDeletionTimeout = prevTimeout
	})

	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-shopmon-prod-environment-1704", Namespace: "default"}}
	pods := &stubPods{}

	const n = 8
	start := make(chan struct{})
	var wg sync.WaitGroup
	errs := make([]error, n)
	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			<-start
			_, errs[i] = ensurePodRecreated(context.Background(), pods, pod, nil)
		}(i)
	}
	close(start)
	wg.Wait()

	var created, inProgress, other int
	for _, err := range errs {
		switch {
		case err == nil:
			created++
		case errors.Is(err, runner.ErrAnalysisInProgress):
			inProgress++
		default:
			other++
			t.Errorf("unexpected error: %v", err)
		}
	}
	if other != 0 {
		t.Fatalf("%d calls failed unexpectedly", other)
	}
	if created != 1 {
		t.Fatalf("created %d pods, want 1", created)
	}
	if inProgress != n-1 {
		t.Fatalf("in-progress results = %d, want %d", inProgress, n-1)
	}
	if pods.deleteCalls != 0 {
		t.Fatalf("concurrent create deleted the live pod %d times", pods.deleteCalls)
	}
	if !pods.exists {
		t.Fatal("winning pod is gone")
	}
	if pods.createCalls < 1 || pods.createCalls > n {
		t.Fatalf("createCalls = %d, want between 1 and %d", pods.createCalls, n)
	}
}

func TestEnsurePodRecreatedDoesNotWaitWhenNameIsFree(t *testing.T) {
	prevTimeout := podDeletionTimeout
	podDeletionTimeout = 50 * time.Millisecond
	t.Cleanup(func() { podDeletionTimeout = prevTimeout })

	pods := &stubPods{}
	pod := &corev1.Pod{ObjectMeta: metav1.ObjectMeta{Name: "sitespeed-shopmon-prod-environment-1704", Namespace: "default"}}

	created, err := ensurePodRecreated(context.Background(), pods, pod, nil)
	if err != nil {
		t.Fatalf("ensurePodRecreated() = %v", err)
	}
	if created.Name != pod.Name {
		t.Fatalf("got name %q", created.Name)
	}

	_, err = ensurePodRecreated(context.Background(), pods, pod, nil)
	if !errors.Is(err, runner.ErrAnalysisInProgress) {
		t.Fatalf("second ensurePodRecreated() = %v, want ErrAnalysisInProgress", err)
	}
	if pods.deleteCalls != 0 {
		t.Fatalf("deleted live pod %d times", pods.deleteCalls)
	}
}

func TestDescribePodWaitUnschedulable(t *testing.T) {
	pod := &corev1.Pod{
		Status: corev1.PodStatus{
			Phase: corev1.PodPending,
			Conditions: []corev1.PodCondition{{
				Type:    corev1.PodScheduled,
				Status:  corev1.ConditionFalse,
				Reason:  "Unschedulable",
				Message: "0/2 nodes are available: 1 Insufficient memory, 1 node(s) didn't match Pod's node affinity/selector.",
			}},
		},
	}
	got := describePodWait(pod)
	if !strings.Contains(got, "phase=Pending") {
		t.Fatalf("describePodWait() = %q, want phase", got)
	}
	if !strings.Contains(got, "Insufficient memory") {
		t.Fatalf("describePodWait() = %q, want scheduling message", got)
	}
}
