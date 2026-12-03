//go:build unix

package executor

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"tick/api"
)

func testSpec(t *testing.T, cmd string) Spec {
	t.Helper()
	home := t.TempDir()
	return Spec{
		JobID:   "job-" + t.Name(),
		Command: cmd,
		Env:     CronEnv(Account{Name: "tester", Home: home}, nil),
		LockDir: filepath.Join(home, "locks"),
	}
}

func checkFilled(t *testing.T, r api.Run) {
	t.Helper()
	if r.ID == "" || r.JobID == "" || r.Host == "" || r.Started.IsZero() || r.Finished.IsZero() || r.Status == "" || r.Attempt < 1 {
		t.Errorf("run not fully filled: %+v", r)
	}
	if r.Finished.Before(r.Started) {
		t.Errorf("finished %v before started %v", r.Finished, r.Started)
	}
	if r.Status != api.RunSucceeded && r.Reason == "" {
		t.Errorf("status %s without a reason", r.Status)
	}
}

func TestRunBasics(t *testing.T) {
	sched := time.Date(2026, 12, 3, 2, 0, 0, 0, time.UTC)
	tests := []struct {
		name       string
		cmd        string
		stdin      string
		wantStatus api.RunStatus
		wantExit   int
		wantOut    string
		wantErr    string
		wantReason string
	}{
		{"success", "echo hello", "", api.RunSucceeded, 0, "hello\n", "", ""},
		{"exit code", "echo boom >&2; exit 3", "", api.RunFailed, 3, "", "boom\n", "exit status 3: boom"},
		{"stdin from percent", "cat", "line1\nline2\n", api.RunSucceeded, 0, "line1\nline2\n", "", ""},
		{"not found", "definitely-not-a-binary-xyz", "", api.RunFailed, 127, "", "not found", "exit status 127"},
		{"signal", "kill -9 $$", "", api.RunFailed, 137, "", "", "killed by signal"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			s := testSpec(t, tc.cmd)
			s.Stdin = tc.stdin
			r := (&Local{Host: "h1"}).Run(context.Background(), s, sched)
			checkFilled(t, r)
			if r.Status != tc.wantStatus || r.ExitCode != tc.wantExit {
				t.Errorf("status/exit = %s/%d, want %s/%d (reason %q)", r.Status, r.ExitCode, tc.wantStatus, tc.wantExit, r.Reason)
			}
			if tc.wantOut != "" && r.StdoutTail != tc.wantOut {
				t.Errorf("stdout = %q, want %q", r.StdoutTail, tc.wantOut)
			}
			if !strings.Contains(r.StderrTail, tc.wantErr) {
				t.Errorf("stderr = %q, want substring %q", r.StderrTail, tc.wantErr)
			}
			if !strings.Contains(r.Reason, tc.wantReason) {
				t.Errorf("reason = %q, want substring %q", r.Reason, tc.wantReason)
			}
			if !r.Scheduled.Equal(sched) || r.Host != "h1" || r.Attempt != 1 {
				t.Errorf("bad metadata %+v", r)
			}
		})
	}
}

func TestCronLikeEnvironment(t *testing.T) {
	t.Setenv("TICK_LEAK_CHECK", "leaked")
	s := testSpec(t, `echo "PATH=$PATH"; echo "SHELL=$SHELL"; echo "HOME=$HOME"; echo "LOGNAME=$LOGNAME"; echo "LEAK=$TICK_LEAK_CHECK"; echo "FOO=$FOO"; pwd -P`)
	s.Env = CronEnv(Account{Name: "tester", Home: s.Env["HOME"]}, map[string]string{"FOO": "bar", "LOGNAME": "evil"})
	r := (&Local{}).Run(context.Background(), s, time.Now())
	home, _ := filepath.EvalSymlinks(s.Env["HOME"])
	for _, want := range []string{"PATH=/usr/bin:/bin\n", "SHELL=/bin/sh\n", "HOME=" + s.Env["HOME"] + "\n", "LOGNAME=tester\n", "LEAK=\n", "FOO=bar\n", home + "\n"} {
		if !strings.Contains(r.StdoutTail, want) {
			t.Errorf("output %q missing %q", r.StdoutTail, want)
		}
	}
}

func TestTimeoutKillsProcessGroup(t *testing.T) {
	dir := t.TempDir()
	marker := filepath.Join(dir, "survived")
	// The grandchild would write the marker after 1s if it survived the group kill.
	s := testSpec(t, "(sleep 1; touch "+marker+") & sleep 30")
	s.Timeout = 150 * time.Millisecond
	start := time.Now()
	r := (&Local{KillGrace: 100 * time.Millisecond}).Run(context.Background(), s, time.Now())
	checkFilled(t, r)
	if r.Status != api.RunTimedOut || !strings.Contains(r.Reason, "timed out after 150ms") {
		t.Fatalf("got %s %q", r.Status, r.Reason)
	}
	if el := time.Since(start); el > 3*time.Second {
		t.Fatalf("took %v, kill did not work", el)
	}
	time.Sleep(1200 * time.Millisecond)
	if _, err := os.Stat(marker); err == nil {
		t.Fatal("grandchild survived the timeout")
	}
}

func TestTimeoutEscalatesToSIGKILL(t *testing.T) {
	s := testSpec(t, "trap '' TERM; sleep 30")
	s.Timeout = 100 * time.Millisecond
	start := time.Now()
	r := (&Local{KillGrace: 100 * time.Millisecond}).Run(context.Background(), s, time.Now())
	if r.Status != api.RunTimedOut || time.Since(start) > 3*time.Second {
		t.Fatalf("got %s after %v", r.Status, time.Since(start))
	}
}

func TestContextCancel(t *testing.T) {
	s := testSpec(t, "sleep 30")
	ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
	defer cancel()
	r := (&Local{KillGrace: 100 * time.Millisecond}).Run(ctx, s, time.Now())
	if r.Status != api.RunFailed || !strings.Contains(r.Reason, "canceled") {
		t.Fatalf("got %s %q", r.Status, r.Reason)
	}
}

func TestOverlapLockSkips(t *testing.T) {
	s := testSpec(t, "sleep 0.5")
	s.Lock = true
	// OnStart fires once the first run's process is up, i.e. while it holds the lock.
	// (Probing the lock from the test would race with the first run taking it.)
	started := make(chan struct{}, 1)
	l := &Local{OnStart: func(api.Run) {
		select {
		case started <- struct{}{}:
		default:
		}
	}}
	var wg sync.WaitGroup
	wg.Add(1)
	var first api.Run
	go func() { defer wg.Done(); first = l.Run(context.Background(), s, time.Now()) }()
	select {
	case <-started:
	case <-time.After(5 * time.Second):
		t.Fatal("first run never started")
	}
	second := l.Run(context.Background(), s, time.Now())
	wg.Wait()
	checkFilled(t, second)
	if second.Status != api.RunSkipped || !strings.Contains(second.Reason, "overlap") {
		t.Fatalf("second run = %s %q, want skipped/overlap", second.Status, second.Reason)
	}
	if first.Status != api.RunSucceeded {
		t.Fatalf("first run = %s %q", first.Status, first.Reason)
	}
	// Lock released afterwards.
	third := l.Run(context.Background(), s, time.Now())
	if third.Status != api.RunSucceeded {
		t.Fatalf("third run = %s %q", third.Status, third.Reason)
	}
}

func TestRetriesWithBackoff(t *testing.T) {
	dir := t.TempDir()
	counter := filepath.Join(dir, "n")
	// Fails twice, then succeeds.
	s := testSpec(t, `n=$(cat `+counter+` 2>/dev/null || echo 0); n=$((n+1)); echo $n > `+counter+`; [ $n -ge 3 ]`)
	s.Retries = 5
	s.Backoff = 10 * time.Second
	var slept []time.Duration
	var attempts []api.Run
	l := &Local{
		Sleep:     func(ctx context.Context, d time.Duration) error { slept = append(slept, d); return nil },
		OnAttempt: func(r api.Run) { attempts = append(attempts, r) },
	}
	r := l.Run(context.Background(), s, time.Now())
	if r.Status != api.RunSucceeded || r.Attempt != 3 {
		t.Fatalf("final = %s attempt %d (%q)", r.Status, r.Attempt, r.Reason)
	}
	if len(attempts) != 2 || attempts[0].Attempt != 1 || attempts[1].Attempt != 2 {
		t.Fatalf("attempts = %+v", attempts)
	}
	if attempts[0].ID == attempts[1].ID || attempts[1].ID == r.ID {
		t.Error("attempt IDs not distinct")
	}
	if !strings.Contains(attempts[0].Reason, "attempt 1 of 6, retrying in 10s") {
		t.Errorf("reason = %q", attempts[0].Reason)
	}
	if want := []time.Duration{10 * time.Second, 20 * time.Second}; len(slept) != 2 || slept[0] != want[0] || slept[1] != want[1] {
		t.Errorf("slept %v, want %v", slept, want)
	}
}

func TestRetriesExhausted(t *testing.T) {
	s := testSpec(t, "exit 1")
	s.Retries = 2
	r := (&Local{}).Run(context.Background(), s, time.Now())
	if r.Status != api.RunFailed || r.Attempt != 3 || !strings.Contains(r.Reason, "attempt 3 of 3") {
		t.Fatalf("got %s attempt %d %q", r.Status, r.Attempt, r.Reason)
	}
}

func TestRetryCanceledDuringBackoff(t *testing.T) {
	s := testSpec(t, "exit 1")
	s.Retries = 3
	s.Backoff = time.Hour
	ctx, cancel := context.WithCancel(context.Background())
	l := &Local{Sleep: func(ctx context.Context, d time.Duration) error { cancel(); return context.Canceled }}
	r := l.Run(ctx, s, time.Now())
	if r.Status != api.RunFailed || r.Attempt != 1 || !strings.Contains(r.Reason, "retry canceled") {
		t.Fatalf("got %s attempt %d %q", r.Status, r.Attempt, r.Reason)
	}
}

func TestBackoff(t *testing.T) {
	if backoff(0, 3) != 0 || backoff(time.Second, 1) != time.Second || backoff(time.Second, 4) != 8*time.Second || backoff(time.Minute, 30) != MaxBackoff {
		t.Fatal("backoff schedule wrong")
	}
}

func TestOutputCapped(t *testing.T) {
	s := testSpec(t, `i=0; while [ $i -lt 200 ]; do echo "line $i"; i=$((i+1)); done`)
	s.MaxOutput = 64
	var live bytes.Buffer
	s.Stdout = &live
	r := (&Local{}).Run(context.Background(), s, time.Now())
	if !strings.HasPrefix(r.StdoutTail, "[tick: ") || !strings.HasSuffix(r.StdoutTail, "line 199\n") {
		t.Fatalf("tail = %q", r.StdoutTail)
	}
	if !strings.Contains(live.String(), "line 0\n") {
		t.Fatal("live tee lost output")
	}
}

func TestAssertionsAfterRun(t *testing.T) {
	dir := t.TempDir()
	s := testSpec(t, "touch "+filepath.Join(dir, "backup.gz")) // exit 0, zero bytes
	s.Expect = map[string]string{"expect.file": filepath.Join(dir, "*.gz"), "expect.minsize": "1KB"}
	r := (&Local{}).Run(context.Background(), s, time.Now())
	if r.Status != api.RunFailed || !strings.Contains(r.Reason, "expect.minsize") || len(r.Assertions) != 2 {
		t.Fatalf("got %s %q %+v", r.Status, r.Reason, r.Assertions)
	}
}

func TestEmptyCommandAndBadShell(t *testing.T) {
	r := (&Local{}).Run(context.Background(), testSpec(t, ""), time.Now())
	checkFilled(t, r)
	if r.Status != api.RunFailed {
		t.Fatal(r.Status)
	}
	s := testSpec(t, "true")
	s.Shell = "/nonexistent/shell"
	r = (&Local{}).Run(context.Background(), s, time.Now())
	checkFilled(t, r)
	if r.Status != api.RunFailed || !strings.HasPrefix(r.Reason, "start:") {
		t.Fatalf("got %s %q", r.Status, r.Reason)
	}
}

func TestBackgroundChildHoldingPipe(t *testing.T) {
	s := testSpec(t, "sleep 5 & echo started")
	start := time.Now()
	r := (&Local{WaitDelay: 100 * time.Millisecond}).Run(context.Background(), s, time.Now())
	if r.Status != api.RunSucceeded || time.Since(start) > 3*time.Second {
		t.Fatalf("got %s %q after %v", r.Status, r.Reason, time.Since(start))
	}
}

func TestTail(t *testing.T) {
	tl := NewTail(5)
	tl.Write([]byte("ab"))
	tl.Write([]byte("cdefg"))
	if string(tl.Bytes()) != "cdefg" || tl.Dropped() != 2 || tl.Total() != 7 {
		t.Fatalf("got %q dropped %d", tl.Bytes(), tl.Dropped())
	}
	tl.Write([]byte("0123456789"))
	if string(tl.Bytes()) != "56789" || tl.Dropped() != 12 {
		t.Fatalf("got %q dropped %d", tl.Bytes(), tl.Dropped())
	}
	tl.Write([]byte("x"))
	if string(tl.Bytes()) != "6789x" {
		t.Fatalf("got %q", tl.Bytes())
	}
}

func TestLockPath(t *testing.T) {
	a, b := LockPath("/l", "a/b"), LockPath("/l", "a_b")
	if a == b || !strings.HasPrefix(a, "/l/a_b-") {
		t.Fatalf("%s %s", a, b)
	}
}

func TestCronEnv(t *testing.T) {
	env := CronEnv(Account{Name: "bob", Home: "/home/bob"}, map[string]string{"PATH": "/opt/bin:/usr/bin", "MAILTO": "x"})
	if env["PATH"] != "/opt/bin:/usr/bin" || env["SHELL"] != "/bin/sh" || env["HOME"] != "/home/bob" || env["USER"] != "bob" || env["MAILTO"] != "x" {
		t.Fatalf("%v", env)
	}
	if m := EnvMap([]string{"A=1", "B=x=y", "bad", "A=2"}); m["A"] != "2" || m["B"] != "x=y" || len(m) != 2 {
		t.Fatalf("%v", m)
	}
}

func TestOnStartSharesID(t *testing.T) {
	var started []api.Run
	l := &Local{OnStart: func(r api.Run) { started = append(started, r) }}
	r := l.Run(context.Background(), testSpec(t, "true"), time.Now())
	if len(started) != 1 || started[0].ID != r.ID || started[0].Status != api.RunStarted {
		t.Fatalf("started = %+v, final %s", started, r.ID)
	}
}
